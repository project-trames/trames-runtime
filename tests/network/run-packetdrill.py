#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run identical, hashed packetdrill scripts on isolated Linux, KVM and Mac HVF."""
import argparse
import collections
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import resource
import shutil
import struct
import subprocess
import tempfile
import time

HERE=Path(__file__).resolve().parent
RUNTIME=HERE.parents[1]

def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def save(p,d):p.write_text(json.dumps(d,indent=2)+'\n')
def packets(path,pcap):
    rows=[]
    observed = None
    if not path.exists():return rows
    with pcap.open('wb') as f:
        f.write(struct.pack('<IHHIIII',0xa1b2c3d4,2,4,0,0,65535,101))
        for line in path.read_text().splitlines():
            stamp,direction,size,data=line.split();size=int(size);payload=bytes.fromhex(data)
            if direction not in ('inject','observed') or len(payload)!=size or size==0 or payload[0]>>4 not in (4,6):raise ValueError('Invalid packet evidence')
            version=payload[0]>>4
            if version==4:
                header=(payload[0]&15)*4
                if header<20 or len(payload)<header or int.from_bytes(payload[2:4],'big')!=len(payload):raise ValueError('Invalid IPv4 capture length')
                protocol=payload[9]
            else:
                header=40
                if len(payload)<header or int.from_bytes(payload[4:6],'big')+40!=len(payload):raise ValueError('Invalid IPv6 capture length')
                protocol=payload[6]
            udp=None
            if protocol==17 and len(payload)>=header+8:
                udp=int.from_bytes(payload[header+4:header+6],'big')-8
                if udp<0 or udp+header+8!=len(payload):raise ValueError('Invalid captured UDP length')
            sec,usec=map(int,stamp.split('.'));f.write(struct.pack('<IIII',sec,usec,size,size));f.write(payload)
            row = dict(timestamp=stamp,direction=direction,bytes=size,ip_version=version,udp_payload_bytes=udp)
            if direction == 'observed':
                observed = payload[:header + 8]
            elif protocol == (1 if version == 4 else 58):
                row['quotes_observed'] = bool(observed) and payload[header + 8:] == observed
            rows.append(row)
    return rows

def outcome(case, code, timed, counts, error, trace=()):
    wire=counts.get('inject',0)>=case['min_inject'] and counts.get('observed',0)>=case['min_observed']
    if timed:return 'timeout'
    if case['kind']=='negative_control':
        actual=case.get('observed_udp_payload_bytes')
        wrong=case.get('rejected_udp_payload_bytes')
        witnessed=actual is not None and actual!=wrong and any(r['direction']=='observed' and r.get('udp_payload_bytes')==actual for r in trace)
        return 'expected_failure' if code!=0 and wire and witnessed and re.search(case['expected_error'],error) else 'failed_control'
    if code==0:
        if case.get('quote_last') and [r['quotes_observed'] for r in trace if 'quotes_observed' in r] != [True]:
            return 'missing_quote_evidence'
        return 'passed' if wire else 'missing_packet_evidence'
    return 'failed'

class MacEnvironment:
    """Private product registry. Every case unshares its own Linux network namespace."""
    def __init__(self, args, work, bins):
        self.args = args
        self.runner = str(args.runner.resolve())
        self.env = dict(os.environ, TRAMES_HOME=str(work / 'registry'))
        self.control('env', 'create', 'wire', '--archive', str(args.rootfs),
                     '--cpus', str(args.cpus), '--memory', f'{args.memory_mib}MiB',
                     '--vulkan', 'false', '--network', 'host' if args.platform == 'mac-guest' else 'none')
        if args.platform == 'mac-hosted':
            self.control('network', 'create', 'loop', '--internal')
            self.control('-e', 'wire', 'config', 'set', 'network.mode', 'bridge', 'network.bridge', 'loop')
        self.control('-e', 'wire', 'config', 'set', 'display.windows', 'false',
                     'components.audio', 'false', 'components.audio_input', 'false',
                     'components.vaapi', 'false', 'components.thunking', 'false')
        self.control('-e', 'wire', 'files', 'cp', '-r', str(bins), 'guest:/opt/gvisor')
        self.control('-e', 'wire', 'permissions', 'deny', '--all')

    def control(self, *options):
        result = subprocess.run([self.runner, *options], env=self.env,
                                capture_output=True, timeout=90)
        if result.returncode:
            raise RuntimeError((options, result.returncode, result.stderr[-1024:]))

    def command(self, tool):
        if self.args.platform == 'mac-guest':
            # The Guest requires a grant even for documentation addresses
            # routed to TUN. Only execute the tool in a new network namespace.
            launch = ['env', 'run', 'wire', '--kernel', 'guest', '--outbound',
                      '--cpus', str(self.args.cpus), '--memory-mib', str(self.args.memory_mib)]
        else:
            launch = ['debug', 'env-run', 'wire', '--no-windows', '--no-pty']
        return [self.runner, *launch, '--', '/bin/sh', '-ec',
                'mkdir -p /results; /usr/bin/unshare -n "$@" & child=$!; wait "$child"',
                'packetdrill-case', '/bin/sh', '-ec',
                'ip link show dev lo >/dev/null; '
                'if ip link show dev eth0 >/dev/null 2>&1; then exit 125; fi; exec "$@"',
                'isolated-packetdrill', *tool]

    def export(self, logs, stem):
        trace = '/results/' + stem + '.hex'
        result = subprocess.run([self.runner, 'debug', 'env-run', 'wire', '--fs', 'get',
                                 trace, str(logs / (stem + '.hex'))],
                                capture_output=True, timeout=30, env=self.env)
        if result.returncode:
            (logs / (stem + '.export-error')).write_bytes(result.stderr)
            (logs / (stem + '.hex')).unlink(missing_ok=True)

def matrix():
    # Resolve the same file we hash, including when run via python3 -I.
    spec = importlib.util.spec_from_file_location('packet_cases', HERE / 'packet_cases.py')
    generator = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(generator)
    return generator.matrix()


def load_scenarios(extended, requested):
    selected = set(requested or ())
    data = {}
    scripts = {}
    base = json.loads((HERE / 'cases.json').read_text())['cases']
    rows = [(case, (HERE / 'cases' / case['script']).read_bytes()) for case in base]
    if extended or selected:
        rows.extend(matrix())
    for case, body in rows:
        name = case['name']
        if name in data:
            raise ValueError('Duplicate scenario: ' + name)
        script = case['script']
        if not body or Path(script).name != script or not script.endswith('.pkt'):
            raise ValueError('Invalid script: ' + name)
        if scripts.setdefault(script, body) != body:
            raise ValueError('Script name collision: ' + script)
        data[name] = (case, body)
    missing = selected.difference(data)
    if missing:
        raise ValueError('Unknown case selection: ' + ', '.join(sorted(missing)))
    return [row for name, row in data.items() if not selected or name in selected]


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('platform',choices=['native','kvm','mac-hosted','mac-guest'])
    p.add_argument('--build',type=Path,required=True)
    p.add_argument('--rootfs',type=Path,required=True)
    p.add_argument('--runner',type=Path)
    p.add_argument('--out',type=Path,required=True)
    p.add_argument('--case',action='append')
    p.add_argument('--extended', action='store_true', help='include generated protocol scenarios')
    p.add_argument('--debug',action='store_true')
    p.add_argument('--mode',choices=['software','upstream'],default='software')
    p.add_argument('--cpus',type=int,default=4)
    p.add_argument('--memory-mib',type=int,default=2048)
    p.add_argument('--timeout',type=int,default=30)
    p.add_argument('--tolerance-usecs',type=int,default=50000)
    a=p.parse_args()
    mac = a.platform in ('mac-hosted', 'mac-guest')
    if a.platform!='native' and not a.runner:p.error('Runtime requires --runner')
    if a.platform=='native' and resource.getrlimit(resource.RLIMIT_MEMLOCK)[0] < 64*1024*1024:
        p.error('Native packetdrill needs a 64 MiB process memlock budget for mlockall and its worker stacks; set the test service LimitMEMLOCK=64M')
    a.build=a.build.resolve();a.rootfs=a.rootfs.resolve();a.out=a.out.resolve()
    record=json.loads((a.build/'build.json').read_text())
    host={'x86_64':'amd64','amd64':'amd64','aarch64':'arm64','arm64':'arm64'}.get(platform.machine().lower())
    if platform.system()!=('Darwin' if mac else 'Linux') or host!=record['target'] or (mac and host!='arm64'):
        p.error('Execution requires a matching host OS and the same ISA as the packetdrill binary and guest')
    if mac and not a.rootfs.is_file():p.error('Mac requires a rootfs tar archive')
    if record['binary_sha256']!=sha(a.build/'packetdrill'):p.error('Packetdrill binary differs from build record')
    try:
        scenarios = load_scenarios(a.extended, a.case)
    except ValueError as error:
        p.error(str(error))
    cases = [case for case, _ in scenarios]
    if any(c.get('quote_last') for c in cases) and record.get('observed_icmp_quote') != 'PD_QUOTE_LAST=1':
        p.error('Rebuild packetdrill for ICMP scenarios quoting the last observed packet')
    a.out.mkdir(parents=True,exist_ok=False);logs=a.out/'logs';logs.mkdir()
    if a.platform=='native':logs.chmod(0o777)
    scripts = a.out / 'scripts'
    scripts.mkdir()
    for case, body in scenarios:
        target = scripts / case['script']
        if not target.exists():
            target.write_bytes(body)
    plan=dict(platform=a.platform,machine='amd64' if record['target']=='amd64' else 'arm64',build=record,
              runner_sha256=sha(a.runner.resolve()) if a.runner else None,mode=a.mode,
              backend='Runtime virtual packet stack in fresh guest netns' if a.platform!='native' else 'Linux kernel in fresh mapped-user/net/mount/pid namespaces',
              cpus=a.cpus,memory_mib=a.memory_mib,timeout=a.timeout,tolerance_usecs=a.tolerance_usecs,
              native_memlock=resource.getrlimit(resource.RLIMIT_MEMLOCK) if a.platform=='native' else None,
              strict_packet_matching=True,offload_requested=a.mode!='software',offload_coverage=False,
              generator_sha256=sha(HERE/'packet_cases.py'),
              cases=[dict(c,sha256=sha(scripts/c['script'])) for c in cases],
              driver_sha256=sha(Path(__file__)),native_isolation_sha256=sha(RUNTIME/'tests/gvisor/native-sandbox.sh'))
    if mac:plan['rootfs_sha256']=sha(a.rootfs)
    save(a.out/'plan.json',plan);results=[]
    def checkpoint():
        save(a.out/'results.json',results);save(a.out/'summary.json',dict(selected=len(cases),completed=len(results),complete=len(cases)==len(results),counts=dict(collections.Counter(r['status'] for r in results))))
    with tempfile.TemporaryDirectory(prefix='packetdrill-',dir=a.out) as temp:
        temp=Path(temp)
        if a.platform=='native':temp.chmod(0o755)
        bins=temp/'bin';bins.mkdir();shutil.copy2(a.build/'packetdrill',bins/'packetdrill');shutil.copytree(scripts,bins/'cases')
        desktop = MacEnvironment(a, temp, bins) if mac else None
        for i,c in enumerate(cases):
            stem=f'case-{i:03d}';work=temp/stem;work.mkdir();work.chmod(0o755)
            env=['/usr/bin/env','PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',*(['PD_SOFTWARE_TUN=1'] if a.mode=='software' else []),'PD_PACKET_LOG=/results/'+stem+'.hex']
            if c.get('quote_last'):
                env.append('PD_QUOTE_LAST=1')
            tool=[*env,'/opt/gvisor/packetdrill',*(['--debug'] if a.debug else []),'-v','--tolerance_usecs='+str(a.tolerance_usecs),'--ip_version='+c['ip_version'],'--local_ip=' + ('192.0.2.2' if c['ip_version']=='ipv4' else 'fd00:100::2'),
                  '--netmask_ip=255.255.255.0','--gateway_ip='+('192.0.2.1' if c['ip_version']=='ipv4' else 'fd00:100::1'),
                  '--remote_ip='+('198.51.100.2/24' if c['ip_version']=='ipv4' else 'fd00:200::2/64'),'/opt/gvisor/cases/'+c['script']]
            store=work/'store'
            if a.platform=='native':
                (work/'root').mkdir();(work/'root').chmod(0o777)
                command=['unshare','--user','--map-users=0:1000000:65536','--map-groups=0:1000000:65536','--setgroups','allow','--setuid','0','--setgid','0','--mount','--uts','--ipc','--net','--pid','--fork','--kill-child=KILL','--','/bin/sh',str(RUNTIME/'tests/gvisor/native-sandbox.sh'),str(a.rootfs),str(bins),str(work),str(logs),'packetdrill',*tool]
            elif desktop:
                command=desktop.command(tool)
            else:
                fixture = work / 'rootfs'
                shutil.copytree(a.rootfs, fixture, symlinks=True)
                dest = fixture / 'opt/gvisor'
                (dest / 'cases').mkdir(parents=True, exist_ok=True)
                shutil.copy2(bins / 'packetdrill', dest / 'packetdrill')
                shutil.copy2(scripts / c['script'], dest / 'cases' / c['script'])
                command=[str(a.runner.resolve()),'run','--cpus',str(a.cpus),'--memory-mib',str(a.memory_mib),'--timeout-ms',str(a.timeout*1000),'--network','full','--store',str(store),'--rootfs',str(fixture),'--','/bin/sh','-ec','mkdir -p /results; /usr/bin/unshare -n "$@" & child=$!; wait "$child"','packetdrill-case',*tool]
            started=time.monotonic();timed=False
            with (logs/(stem+'.stdout')).open('wb') as stdout,(logs/(stem+'.stderr')).open('wb') as stderr:
                try:code=subprocess.run(command,stdout=stdout,stderr=stderr,timeout=a.timeout+15,env=desktop.env if desktop else None).returncode
                except subprocess.TimeoutExpired:code=-1;timed=True
            if desktop and not timed:
                desktop.export(logs,stem)
            if a.platform=='kvm' and not timed:
                with (logs/(stem+'.hex')).open('wb') as output:
                    exported=subprocess.run([str(a.runner.resolve()),'read-file','--store',str(store),'--','/results/'+stem+'.hex'],stdout=output,stderr=subprocess.PIPE,timeout=20)
                    if exported.returncode:(logs/(stem+'.export-error')).write_bytes(exported.stderr)
            error=(logs/(stem+'.stderr')).read_text(errors='replace')
            trace=packets(logs/(stem+'.hex'),logs/(stem+'.pcap'))
            counts=collections.Counter(r['direction'] for r in trace)
            status=outcome(c,code,timed,counts,error,trace)
            results.append(dict(case=c['name'],kind=c['kind'],status=status,code=code,seconds=time.monotonic()-started,packets=dict(counts),log_stem=stem,error=error,command=command));checkpoint()
            print(a.platform,c['name'],status,dict(counts),flush=True)
            # Bound disk usage independently of the number of KVM cases.
            if a.platform == 'kvm':
                shutil.rmtree(work)
    checkpoint()
    return 0 if all(r['status'] in ('passed','expected_failure') for r in results) else 1

if __name__=='__main__':raise SystemExit(main())
