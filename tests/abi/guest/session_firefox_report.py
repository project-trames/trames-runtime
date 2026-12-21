#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Recheck browser output and correlate an optional WHPX kernel sample trace."""
import argparse
import bisect
from collections import Counter
from contextlib import redirect_stdout
import csv
import json
import math
from pathlib import Path
import re
import statistics
import subprocess
import sys


def percentile(values, q):
    return sorted(values)[math.ceil(q * len(values)) - 1]


def relay_frames(trace):
    """Match complete frames by byte count, with no assumption of equal clock origins."""
    server, frames = trace['server'], trace['frames']
    if not frames or frames[0]['command'] != 'greeting' or frames[0]['sent'] != 0:
        raise ValueError('missing greeting')

    def ends(chunks, sizes):
        it = iter(chunks)
        previous = server['connected']
        ends = []
        for size in sizes:
            if size <= 0:
                raise ValueError('empty frame')
            while size:
                stamp, n = next(it, (0, 0))
                # No pipelining. The next request requires the previous reply.
                if stamp < previous or not 0 < n <= size:
                    raise ValueError('missing, merged or out-of-order stream data')
                size -= n
                previous = stamp
            ends.append(stamp)
        if next(it, None) is not None:
            raise ValueError('extra stream data')
        return ends

    requests = ends(server['input'], [f['sent'] for f in frames[1:]])
    responses = ends(server['output'], [f['received'] for f in frames])
    # host_begin <= node_input + offset <= node_output + offset <= host_end
    # Intersect all bounds. Never assume a symmetric round trip.
    lower, upper = 0, frames[0]['end'] - responses[0]
    rows = []
    for i, f in enumerate(frames[1:]):
        begin, end = f['begin'], f['end']
        a, b = requests[i], responses[i+1]
        if not (frames[i]['end'] <= begin <= end and responses[i] <= a <= b):
            raise ValueError('non-sequential request')
        lower = max(lower, begin - a)
        upper = min(upper, end - b)
        rows.append((f['command'], b-a, end-b))
    if lower > upper:
        raise ValueError('inconsistent host and Node clocks')
    return lower, upper, rows


def phase_metrics(trace):
    server = trace['server']
    lower, upper, rows = relay_frames(trace)
    steps = [server[k] for k in ('listening', 'spawning', 'spawned', 'connected')]
    if steps[0] < 0 or steps != sorted(steps) or server['attempts'] < 1:
        raise ValueError('invalid startup markers')
    reads = server['reads']
    if len(reads) != 220 or any(not 0 <= a <= b or n <= 0 for a, b, n in reads):
        raise ValueError('expected four pages and 216 image reads')
    if not rows or rows[0][0] != 'WebDriver:NewSession' or rows[-1][0] != 'Marionette:Quit':
        raise ValueError('incomplete browser session')
    actions = [r for r in rows if r[0] == 'WebDriver:PerformActions']
    if len(actions) != 11:
        raise ValueError('expected one keyboard and ten wheel commands')
    metrics = dict(exec_to_node_min_ms=lower/1000, exec_to_node_max_ms=upper/1000,
                   node_to_spawn_ms=steps[1]/1000, spawn_ms=(steps[2]-steps[1])/1000,
                   spawn_to_connect_ms=(steps[3]-steps[2])/1000,
                   connect_to_greeting_ms=(server['output'][0][0]-steps[3])/1000,
                   connect_attempts=server['attempts'],
                   fixture_read_ms=sum(b-a for a, b, _ in reads)/1000)
    for name, samples in [('session', rows[:1]), ('keys', actions[:1]), ('wheel', actions[1:])]:
        metrics[name + '_browser_ms'] = statistics.median(b for _, b, _ in samples)/1000
        residual = statistics.median(r for _, _, r in samples)
        metrics[name + '_return_min_ms'] = (residual-upper)/1000
        metrics[name + '_return_max_ms'] = (residual-lower)/1000
    return metrics


def metrics(result):
    burst = result['burst']
    start, end = burst['start'], burst['finish']
    responses = {int(name[:-4]): t for name, t, *_ in burst['requests']}
    done = dict(burst['decoded'])
    if (len(done) != 112 or done.keys() != responses.keys() or
            any(not start <= responses[i] <= t <= end for i, t in done.items())):
        raise ValueError('unpaired or out-of-order image timestamps')
    times = sorted(done.values())
    last = max(responses.values())
    row = dict(ready_s=result['milestones_s']['ready'], keys_ms=result['keys_ms'],
               wheel_ms=statistics.median(result['wheel_command_ms']),
               http_ms=last-start, decoded_at_http=sum(t <= last for t in times),
               decoded_at_1s=sum(t <= start + 1000 for t in times),
               all_ms=end-start, tail_ms=end-last,
               gap_ms=max(b-a for a, b in zip(times, times[1:])),
               response_to_callback_p95_ms=percentile([t-responses[i] for i, t in done.items()], .95))
    stamps = result['milestones_s']
    if 'connected' in stamps:
        row.update(exec_to_greeting_s=stamps['connected'],
                   new_session_s=stamps['ready']-stamps['connected'],
                   input_page_s=stamps['loaded input']-stamps['ready'],
                   input_s=stamps['input ok']-stamps['loaded input'])
    if 'exec_exit_s' in result:
        row['burst_to_exit_s'] = result['exec_exit_s']-stamps['burst']
    for name, phase in zip(('first', 'repeat'), result['scroll']['passes']):
        frames = phase['frames']
        gaps = [b-a for a, b in zip(frames, frames[1:])]
        row[name + '_hz'] = phase['hz']
        for q in (95, 99):
            row[f'{name}_p{q}_ms'] = percentile(gaps, q/100)
        row[name + '_max_ms'] = max(gaps)
    return row


def memory(directory):
    def counters(filename):
        result = {}
        section = None
        for line in (directory / filename).read_text().splitlines():
            if line.startswith('/proc/'):
                section = line
            elif line.startswith(('pgscan_direct ', 'pgsteal_direct ', 'oom_kill ')):
                key, value = line.split()
                result[key] = int(value)
            elif section == '/proc/pressure/memory' and line.startswith(('some ', 'full ')):
                kind, *items = line.split()
                fields = dict(item.split('=', 1) for item in items)
                result[f'psi_memory_{kind}_us'] = int(fields['total'])
        return result
    before, after = counters('before.txt'), counters('after.txt')
    delta = {k: after[k] - before[k] for k in before if k in after}
    if any(value < 0 for value in delta.values()):
        raise ValueError('memory counters reset during the trial')
    return delta


def outcomes(folder, trial):
    row = {k: trial[k] for k in ('application', 'survived', 'observer_exit') if k in trial}
    # An interrupted snapshot or a replacement session cannot prove a delta.
    if trial.get('survived') and trial.get('observer_exit') == 0:
        row.update(memory(folder))
    log = folder / 'browser.log'
    if log.is_file():
        lines = log.read_text(errors='replace').splitlines()
        pids = [line.split() for line in lines if line.startswith('FIREFOX_PID ')]
        if len(pids) == 1 and len(pids[0]) == 2 and pids[0][1].isdigit():
            row['firefox_pid'] = int(pids[0][1])
        exits = [line.split() for line in lines if line.startswith('FIREFOX_EXIT ')]
        # A content process can die while the parent and observer still
        # respond. Do not infer the parent's wait status or an OOM cause.
        children = [dict(pid=int(match[1]), signal=int(match[2])) for line in lines
                    if (match := re.search(r'\bprocess (\d+) exited on signal (\d+)\b', line))]
        if children:
            row['child_signals'] = children
        # A timed-out shutdown can end in a numeric crash-reporter exit.
        # Preserve Firefox's reason separately from the wait status.
        marker = 'FATAL ERROR: AsyncShutdown timeout in '
        for line in lines:
            if line.startswith(marker):
                phase, _, details = line[len(marker):].partition(' Conditions: ')
                row['shutdown_timeout'] = phase
                try:
                    blockers, _ = json.JSONDecoder().raw_decode(details)
                except ValueError:
                    break  # The browser may have closed the stream mid-record.
                if isinstance(blockers, list):
                    row['shutdown_blockers'] = [b['name'] for b in blockers
                                                if isinstance(b, dict) and isinstance(b.get('name'), str)]
                break
        if len(exits) == 1 and len(exits[0]) == 3:
            _, code, signal = exits[0]
            if code == 'null' and signal.startswith('SIG'):
                row['firefox_signal'] = signal
            elif code.isdigit() and signal == 'null':
                row['firefox_exit'] = int(code)
    return row


def summarize(directory, runs, sampled):
    from arm_interactive import verify_browser
    rows = []
    for trial in runs['trials']:
        row = {k: trial[k] for k in ('mode', 'pair', 'complete')}
        folder = directory / trial['directory']
        row.update(outcomes(folder, trial))
        if row['complete']:
            if not trial['application'] or not trial['survived'] or trial['observer_exit']:
                raise ValueError('invalid completion')
            result = json.loads((folder / 'result.json').read_text())
            if ('host_clock_us' in result['burst']) != sampled:
                raise ValueError('provide --kernel and --trace only for a sampled Guest run')
            # Preserve stdout for the machine-readable report.
            with redirect_stdout(sys.stderr):
                verify_browser(result, folder, (folder / 'browser.log').read_text(errors='replace').splitlines())
            row.update(metrics(result))
            if 'start_s' in trial:
                row.update(start_s=trial['start_s'], stop_s=trial['stop_s'])
            if ('phases' in result) != ('phase_server_sha256' in runs):
                raise ValueError('diagnostic trace does not match the run configuration')
            if 'phases' in result:
                row.update(phase_metrics(result['phases']))
            row['version'] = result['version']
        rows.append(row)
    if len({row['version'] for row in rows if row['complete']}) > 1:
        raise ValueError('different Firefox versions')
    return rows


def paired(rows, rounds, order):
    expected = [(i+1, mode) for i in range(rounds)
                for mode in (order if i % 2 == 0 else order[::-1])]
    if ([(r['pair'], r['mode']) for r in rows] != expected
            or not all(r['complete'] for r in rows)):
        return None
    # A successful parent can still have a killed child. Preserve diagnostics
    # in each trial without averaging PIDs, exit statuses or signal lists.
    metadata = {'pair', 'mode', 'complete', 'version', 'application', 'survived',
                'observer_exit', 'firefox_pid', 'firefox_exit', 'firefox_signal',
                'shutdown_timeout', 'shutdown_blockers', 'child_signals'}
    metrics = [k for k in rows[0] if k not in metadata]
    summary = {}
    for key in metrics:
        if not all(key in r for r in rows):
            continue
        values = {m: [r[key] for r in rows if r['mode'] == m] for m in order}
        data = {m: statistics.median(v) for m, v in values.items()}
        if len(order) == 2:
            data['guest_minus_hosted'] = [g-h for g, h in zip(values['guest'], values['hosted'])]
        summary[key] = data
    return summary


def text_lookup(kernel, nm):
    # Resolve kernel text with the exact unstripped ELF. Skip alignment
    # gaps; attributing them to the preceding function biases the counts.
    symbols = {}
    for line in subprocess.check_output([nm, '-n', '-S', '-C', kernel], text=True).splitlines():
        fields = line.split(None, 3)
        if len(fields) == 4 and fields[2] in ('t', 'T') and int(fields[1], 16):
            symbols[int(fields[0], 16)] = (int(fields[1], 16), fields[3].split(' (.llvm.')[0])
    bases = sorted(symbols)
    if not bases:
        raise ValueError('missing kernel text symbols')

    def lookup(pc):
        if not pc:
            return '[user or startup]'
        index = bisect.bisect_right(bases, pc) - 1
        base = bases[index]
        size, name = symbols[base]
        return name if base <= pc < base + size else '[unknown]'

    return lookup


def profile(kernel, trace, result, nm, cpus):
    lookup = text_lookup(kernel, nm)
    burst = result['burst']
    before, elapsed, after = min(burst['host_clock_us'], key=lambda b: b[2] - b[0])
    if after < before or elapsed < burst['finish']:
        raise ValueError('invalid clock bracket')
    offset = (before + after) / 2 - elapsed * 1000
    begin = offset + burst['start'] * 1000
    last = offset + max(t for _, t, *_ in burst['requests']) * 1000
    end = offset + burst['finish'] * 1000
    phases = {'until_last_response': Counter(), 'after_last_response': Counter()}
    states = {phase: Counter() for phase in phases}
    per_cpu = Counter()
    previous = {}
    with trace.open(newline='') as stream:
        for stamp, cpu, pc, activity, entries in csv.reader(stream):
            stamp, cpu, entries = int(stamp), int(cpu), int(entries)
            earlier, count = previous.get(cpu, (0, 0))
            if stamp < earlier or entries <= count:
                raise ValueError('inconsistent sample order')
            previous[cpu] = (stamp, entries)
            if begin <= stamp <= end:
                symbol = lookup(int(pc, 16))
                phase = 'until_last_response' if stamp <= last else 'after_last_response'
                phases[phase][symbol] += 1
                states[phase][int(activity)] += 1
                per_cpu[cpu] += 1
    if (not all(phases.values()) or per_cpu.keys() != previous.keys()
            or set(per_cpu) != set(range(cpus))):
        raise ValueError('missing samples in burst')
    return dict(clock_roundtrip_us=after-before, samples_by_cpu=dict(per_cpu), activity=states,
                phases={name: dict(counts.most_common()) for name, counts in phases.items()})


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--trace', type=Path)
    parser.add_argument('--disk-trace', type=Path, help='single stopped POSIX Guest run with --phases')
    parser.add_argument('--nm', default='nm')
    args = parser.parse_args()
    if bool(args.kernel) != bool(args.trace):
        parser.error('pass the ELF and trace together')
    if args.disk_trace and args.trace:
        parser.error('use separate disk and WHPX traces')
    manifest = json.loads((args.directory / 'runs.json').read_text())
    rows = summarize(args.directory, manifest, bool(args.trace))
    report = dict(trials=rows)
    if args.trace or args.disk_trace:
        trial, = manifest['trials']
        if trial['mode'] != 'guest' or not trial['complete']:
            parser.error('a trace requires one successful Guest run')
        result = json.loads((args.directory / trial['directory'] / 'result.json').read_text())
        if args.disk_trace:
            from session_disk_trace import disk_phases
            if 'phases' not in result or 'start_ns' not in result['phases']:
                parser.error('disk timing requires --phases and a POSIX host')
            report['disk'] = disk_phases(args.disk_trace, manifest['cpus'], result)
        else:
            report['profile'] = profile(args.kernel, args.trace, result, args.nm, manifest['cpus'])
    else:
        order = manifest.get('order', [r['mode'] for r in rows if r['pair'] == 1])
        report['medians'] = paired(rows, manifest['rounds'], order) if rows else None
    print(json.dumps(report, indent=2, ensure_ascii=False))
    if report.get('medians', {}) is None:
        raise SystemExit('missing or failed trials, no aggregate')
