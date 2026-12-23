#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Full original case selection on a shared Linux host and the production KVM CLI.

Native tests run with mapped non-root host identities inside a private root and
fresh namespaces. Guest chunks use fresh stores; only strict XML is accepted.
No test source, assertion or disabled-case selection is rewritten.
"""
import argparse
import collections
import json
import hashlib
import fnmatch
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from chunks import Progress, xml_rows
from integrity import audit
from run import (PEER_SUITES, SINGLE_CASE_SUITES, TRACEE_WAIT, UPSTREAM_WAIT_TIMEOUTS, classify,
                 digest, execute, guest_binary, guest_wrapper, reference_nofile, save, suite_flags)

HERE = Path(__file__).resolve().parent


def retry_selection(suites, inventory, previous, rows, platform, runner_sha256, *, test_on_gvisor=False):
    from compare import userspace_abi
    if userspace_abi(previous) != test_on_gvisor:
        raise ValueError('Retry upstream ABI mode differs')
    current_hashes = {g['suite']: g['sha256'] for g in inventory['groups']}
    if previous['platform'] != platform or any(current_hashes.get(s['name']) != s['sha256'] for s in previous['suites']):
        raise ValueError('Retry platform or test binaries differ')
    if previous.get('runner_sha256') != runner_sha256:
        raise ValueError('Retry runtime differs')
    failures = {(r['suite'], r['case']) for r in rows
                if r['status'] not in ('passed', 'skipped', 'not_applicable_guest_abi')}
    selected = [dict(suite, cases=[c for c in suite['cases'] if (suite['name'], c) in failures])
                for suite in suites]
    selected = [suite for suite in selected if suite['cases']]
    if not selected: raise ValueError('No failing cases selected for retry')
    return selected


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('platform', choices=['native', 'kvm'])
    p.add_argument('--binaries', type=Path, required=True)
    p.add_argument('--inventory', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--runner', type=Path)
    p.add_argument('--suites', help='Optional explicit diagnostic selection')
    p.add_argument('--chunk-size', type=int, default=50)
    p.add_argument('--timeout', type=float, default=20)
    p.add_argument('--cpus', type=int, default=4)
    p.add_argument('--memory-mib', type=int, default=512)
    p.add_argument('--resume', action='store_true')
    p.add_argument('--test-on-gvisor', action='store_true')
    p.add_argument('--case-filter', help='Colon-separated fnmatch patterns for explicit diagnostic selection')
    p.add_argument('--retry-failed-from', type=Path, help='Retry only nonpassing/non-skipped cases from a complete matching run')
    a = p.parse_args()
    if a.platform == 'native' and a.test_on_gvisor:
        p.error('the userspace-kernel ABI mode only applies to Trames')
    if a.platform == 'kvm' and not a.runner: p.error('KVM requires --runner')
    if a.chunk_size < 1: p.error('chunk size must be positive')
    binaries, rootfs, out = a.binaries.resolve(), a.rootfs.resolve(), a.output.resolve()
    inventory = json.loads(a.inventory.read_text())
    integrity = audit(binaries, inventory)
    if not integrity['selection_complete']: raise RuntimeError(integrity['errors'])
    out.mkdir(parents=True, exist_ok=a.resume)
    logs = out/'logs'; logs.mkdir(exist_ok=a.resume); logs.chmod(0o777)
    selected = set(a.suites.split(',')) if a.suites else None
    suites = [dict(name=g['suite'], sha256=g['sha256'], cases=[c for c in g['enabled'] if not a.case_filter or any(fnmatch.fnmatchcase(c,pattern) for pattern in a.case_filter.split(':'))])
              for g in inventory['groups'] if g['enabled'] and (selected is None or g['suite'] in selected)]
    if not suites or selected and selected != {s['name'] for s in suites}: raise ValueError('Invalid/empty selection')
    if a.retry_failed_from:
        from compare import checked_results
        previous, prior_rows = checked_results(a.retry_failed_from)
        suites = retry_selection(suites, inventory, previous, prior_rows, a.platform,
                                 digest(a.runner.resolve()) if a.runner else None,
                                 test_on_gvisor=a.test_on_gvisor)
    fingerprint=hashlib.sha256()
    for path in sorted(rootfs.rglob('*')):
        fingerprint.update(str(path.relative_to(rootfs)).encode()+b'\0')
        if path.is_symlink(): fingerprint.update(os.readlink(path).encode())
        elif path.is_file(): fingerprint.update(bytes.fromhex(digest(path)))
    import resource
    plan = dict(nofile_soft=reference_nofile({'nofile': resource.getrlimit(resource.RLIMIT_NOFILE)}),
                tool_sha256={name: digest(HERE/name) for name in
                    [Path(__file__).name,'run.py','chunks.py','integrity.py','compare.py','native-sandbox.sh']},
                retry_failed_from=str(a.retry_failed_from.resolve()) if a.retry_failed_from else None,
                rootfs_sha256=fingerprint.hexdigest(), test_on_gvisor=a.test_on_gvisor,
                harness_sha256=digest(Path(__file__)), platform=a.platform, machine=os.uname().machine, suites=suites,
                upstream_disabled=inventory['disabled'], cpus=a.cpus, memory_mib=a.memory_mib,
                case_execution=dict(timeout_base=a.timeout, upstream_wait_timeouts=UPSTREAM_WAIT_TIMEOUTS),
                diagnostic_variants=inventory.get('diagnostic_variants', []),
                native_isolation='user uid/gid 0..65535 -> host 1000000..1065535; private root; fresh mount,pid,net,ipc,uts',
                chunk_size=1 if a.platform == 'native' else a.chunk_size,
                blocked_targets=integrity['blocked_targets'],
                peer_fixture_sha256=digest(binaries/'peer-fixture') if any(s['name'] in PEER_SUITES for s in suites) else None,
                peer_scope='independent_guest_processes_no_host_passthrough' if a.platform=='kvm' else 'independent_native_processes',
                runner_sha256=digest(a.runner.resolve()) if a.runner else None)
    if a.resume and json.loads((out/'plan.json').read_text()) != plan: raise ValueError('Resume plan differs')
    save(out/'plan.json', plan)
    rows = json.loads((out/'results.json').read_text()) if a.resume and (out/'results.json').exists() else []
    done = {(r['suite'], r['case']) for r in rows}
    serial = len(list(logs.glob('*.stdout')))
    def timeout(suite, case):
        return max(a.timeout, UPSTREAM_WAIT_TIMEOUTS.get(suite, {}).get(case, 0))
    def checkpoint():
        save(out/'results.json', rows)
        save(out/'summary.json', dict(platform=a.platform, completed=len(rows),
            selected=sum(len(s['cases']) for s in suites), counts=dict(collections.Counter(r['status'] for r in rows)),
            complete=len(rows) == sum(len(s['cases']) for s in suites)))
    with tempfile.TemporaryDirectory(prefix='gvisor-'+a.platform+'-', dir=out) as temp:
        temp = Path(temp); temp.chmod(0o755)
        fixture = temp/'rootfs'
        if a.platform == 'kvm':
            shutil.copytree(rootfs, fixture, symlinks=True)
            (fixture/'opt/gvisor').mkdir(parents=True)
            shutil.copytree(binaries/'runfiles', fixture/'opt/gvisor/runfiles', symlinks=True)
            if any(s['name'] in PEER_SUITES for s in suites): shutil.copy2(binaries/'peer-fixture',fixture/'opt/gvisor/peer-fixture')
        def attempt(suite, cases):
            nonlocal serial
            if not cases: return
            stem = 'case-%06d' % serial; serial += 1
            work = temp/stem; work.mkdir(); work.chmod(0o755)
            stdout, stderr, xml = (logs/(stem+x) for x in ['.stdout','.stderr','.xml'])
            store = work/'store'
            if a.platform == 'native':
                (work/'root').mkdir()
                os.chown(work/'root', 1000000, 1000000)
                command = ['unshare','--user','--map-users=0:1000000:65536',
                    '--map-groups=0:1000000:65536','--setgroups','allow','--setuid','0','--setgid','0',
                    '--mount','--uts','--ipc','--net','--pid','--fork','--kill-child=KILL',
                    '--','/bin/sh',str(HERE/'native-sandbox.sh'),str(rootfs),str(binaries),str(work),str(logs),suite,
                    '/opt/gvisor/'+suite+'_test',*suite_flags(suite),'--gtest_color=no',
                    '--gtest_filter='+':'.join(cases),'--gtest_output=xml:/results/'+xml.name]
            else:
                wrapper = guest_wrapper(suite,pid2=True,nofile=plan['nofile_soft'],test_on_gvisor=a.test_on_gvisor,mount_fusectl=True)
                # The CLI owns a native PTY for this suite; propagate an inherited fd.
                if suite == 'host_pty': wrapper='exec 3<&0; export TEST_HOST_PTY_FD=3; '+wrapper
                command = [str(a.runner.resolve()),'run','--cpus',str(a.cpus),'--memory-mib',str(a.memory_mib),
                    '--timeout-ms',str(int((30+sum(timeout(suite,c) for c in cases))*1000)),
                    '--network','full','--setenv','GVISOR_PLATFORM_SUPPORT=32BIT:FALSE,ALIGNMENT_CHECK:FALSE,INT3:TRUE,VSYSCALL:FALSE,MULTIPROCESS:TRUE','--store',str(store),'--rootfs',str(fixture)]
                if suite == 'host_pty': command += ['-t']
                command += ['--','/bin/sh','-ec',wrapper,'trames-gvisor','/tmp/gvisor',
                    *guest_binary(suite),*suite_flags(suite),'--gtest_color=no',
                    '--gtest_filter='+':'.join(cases),'--gtest_output=xml:/tmp/gvisor/result.xml']
            progress = Progress(stdout,cases,lambda case:timeout(suite,case) if case else 60)
            code,timed,seconds = execute(command,stdout,stderr,60+sum(timeout(suite,c) for c in cases),
                progress=progress,min_free=512<<20,host_pty=suite=='host_pty')
            progress.remaining()
            if a.platform == 'native' and code != 0 and not progress.completed and not progress.active:
                raise RuntimeError('Native sandbox failed before test execution: '+str(stderr))
            if a.platform == 'kvm' and not timed:
                try:
                    with xml.open('wb') as target:
                        result = subprocess.run([str(a.runner.resolve()),'read-file','--store',str(store),'--','/tmp/gvisor/result.xml'],stdout=target,stderr=subprocess.PIPE,timeout=20)
                    if result.returncode: (logs/(stem+'.export-error')).write_bytes(result.stderr)
                except subprocess.TimeoutExpired:
                    (logs/(stem+'.export-error')).write_text('XML export timed out\n')
            parsed = xml_rows(xml,code,cases,stderr) if not timed else None
            shutil.rmtree(work)
            if parsed is not None:
                if a.platform == 'kvm' and suite == '32bit':
                    for row in parsed:
                        if row['status'] == 'passed':
                            row['raw_status'] = 'passed'
                            row['status'] = 'not_applicable_guest_abi'
                            row['messages'] = ['LP64-only guest: upstream 32BIT:FALSE branch executes no assertion.']
                rows.extend(dict(r,suite=suite,code=code,log_stem=stem,process_seconds=seconds) for r in parsed)
                checkpoint()
                print(a.platform,len(rows),suite,len(cases),dict(collections.Counter(r['status'] for r in parsed)),flush=True)
            elif len(cases) == 1:
                status,messages = classify(xml,code,timed,cases[0])
                rows.append(dict(suite=suite,case=cases[0],status=status,messages=messages,code=code,seconds=seconds,log_stem=stem))
                checkpoint(); print(a.platform,len(rows),suite,cases[0],status,flush=True)
            else:
                # No success from console output: rerun a partition for valid XML.
                completed = [c for c in cases if c in progress.completed]
                active = progress.active if progress.active in cases and progress.active not in completed else None
                if completed and len(completed)<len(cases):
                    attempt(suite,completed)
                    if active: attempt(suite,[active])
                    attempt(suite,[c for c in cases if c not in completed and c!=active])
                else:
                    mid=len(cases)//2; attempt(suite,cases[:mid]); attempt(suite,cases[mid:])
        for suite in suites:
            name=suite['name']; remaining=[c for c in suite['cases'] if (name,c) not in done]
            if a.platform == 'kvm':
                binary=fixture/'opt/gvisor'/(name+'_test'); shutil.copy2(binaries/binary.name,binary)
            size=1 if a.platform=='native' or name in SINGLE_CASE_SUITES else a.chunk_size
            for i in range(0,len(remaining),size):
                chunk=remaining[i:i+size]
                if TRACEE_WAIT in chunk and len(chunk)>1:
                    at=chunk.index(TRACEE_WAIT); attempt(name,chunk[:at]); attempt(name,[TRACEE_WAIT]); attempt(name,chunk[at+1:])
                else: attempt(name,chunk)
            if a.platform=='kvm': binary.unlink()
    checkpoint()
    expected={(s['name'],c) for s in suites for c in s['cases']}
    actual={(r['suite'],r['case']) for r in rows}
    if expected != actual or len(actual)!=len(rows): raise RuntimeError('Result selection mismatch')
    print(json.dumps(json.loads((out/'summary.json').read_text()),indent=2))
    return 0

if __name__ == '__main__': raise SystemExit(main())
