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


def incomplete(folder, trial):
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
        if not row['complete']:
            row.update(incomplete(folder, trial))
        else:
            if not trial['application'] or not trial['survived'] or trial['observer_exit']:
                raise ValueError('invalid completion')
            result = json.loads((folder / 'result.json').read_text())
            if ('host_clock_us' in result['burst']) != sampled:
                raise ValueError('provide --kernel and --trace only for a sampled Guest run')
            # Preserve stdout for the machine-readable report.
            with redirect_stdout(sys.stderr):
                verify_browser(result, folder, (folder / 'browser.log').read_text(errors='replace').splitlines())
            row.update(metrics(result), **memory(folder))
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
    metrics = [k for k in rows[0] if k not in ('pair', 'mode', 'complete', 'version')]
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


def profile(kernel, trace, result, nm, cpus):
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
    parser.add_argument('--nm', default='nm')
    args = parser.parse_args()
    if bool(args.kernel) != bool(args.trace):
        parser.error('pass the ELF and trace together')
    manifest = json.loads((args.directory / 'runs.json').read_text())
    rows = summarize(args.directory, manifest, bool(args.trace))
    report = dict(trials=rows)
    if args.trace:
        trial, = manifest['trials']
        if trial['mode'] != 'guest' or not trial['complete']:
            parser.error('a trace requires one successful Guest run')
        result = json.loads((args.directory / trial['directory'] / 'result.json').read_text())
        report['profile'] = profile(args.kernel, args.trace, result, args.nm, manifest['cpus'])
    else:
        order = manifest.get('order', [r['mode'] for r in rows if r['pair'] == 1])
        report['medians'] = paired(rows, manifest['rounds'], order) if rows else None
    print(json.dumps(report, indent=2, ensure_ascii=False))
    if report.get('medians', {}) is None:
        raise SystemExit('missing or failed trials, no aggregate')
