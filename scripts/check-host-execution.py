#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Host embedding may initialize once, observe, submit original work or cancel.

It cannot request a cohort join or execute guest CPUs on the waiting thread.
"""
from pathlib import Path
import re
import runpy

root = Path(__file__).resolve().parents[1]
session = root / 'crates/trames-session/src'
production = runpy.run_path(str(Path(__file__).with_name('production-source.py')))['production']
linux = (root / 'crates/trames-linux/src/lib.rs').read_text()
host = linux.split('pub trait GuestOutput {', 1)[1].split('pub mod execution_io {', 1)[0]
live = linux.split('pub trait Output {', 1)[1].split('#[derive(Default)]', 1)[0]
assert len(re.findall(r'fn initialize\(', host)) == 1
assert not re.search(r'fn initialize\(|&mut trames_vfs::Vfs', live)
for text in (host, live):
    text = re.sub(r'//[^\n]*', '', text)
    assert not re.search(r'\b(?:poll_control|control|live_host_processes)\b', text)

# Resource limits also have an initialize method. Only exclude the two
# limits calls with a limits slice. A VFS handoff through any receiver still
# counts, including after the receiver has been rebound.
def host_initializers(source):
    limits = r'\blimits\s*\.\s*initialize\s*\(\s*&(?:policy|attrs)\.limits\s*,'
    calls = re.sub(limits, '', source)
    return re.findall(r'\.\s*initialize\s*\(', calls)


assert not host_initializers('child.limits.initialize(\n &attrs.limits, fixed)')
assert len(host_initializers('limits.initialize(&mut vfs); io . initialize (&mut vfs)')) == 2
bootstrap = production((session / 'lib.rs').read_text())
assert len(host_initializers(bootstrap)) == 1
handoff = re.search(r'\boutput\s*\.\s*initialize\s*\(\s*&mut\s+self\.linux\.vfs\s*\)', bootstrap)
assert handoff and handoff.start() < bootstrap.index('let workers = workers::Pool')
process = production((session / 'process.rs').read_text())
assert 'execution_io::Output as GuestOutput' in process
assert not re.search(r'\.cpu\s*\.run\w*\(|run_coordinated|serial_quantum|C::PARALLEL', process)
for path in session.glob('process*.rs'):
    if path.name.startswith('.') or path.name.endswith('_tests.rs'):
        continue
    text = production(path.read_text())
    assert not host_initializers(text), path
    assert not re.search(r'trames_linux::GuestOutput|\.poll_control\(|io\.control\(', text), path
    if not path.name.startswith('process_lifecycle'):
        assert not re.search(r'\.cpu\s*\.run\w*\(|kernel\.engine|self\.engine', text), path
engine = (root / 'crates/trames-engine/src/lib.rs').read_text()
assert not re.search(r'\bPARALLEL\b|run_coordinated|run_scheduled_(?:memory_pause|deferred)|fn run_(?:quiesced|parallel)', engine)

# Linux tasks carry the selected CPU's opaque image settings. Software
# optimization flags and the JIT observation interval belong to the backend.
def check_settings(source):
    forbidden = re.search(
        r'\b(?:ExecutionOptions|interpreter_(?:data_tlb|cooperative|cached_extensions|fusion)|'
        r'native_stub_fusion|OBSERVATION_POLL)\b', production(source))
    assert not forbidden, ('executor-specific settings in session', forbidden[0])

for name in ('registers', 'process', 'process_birth', 'process_exec', 'process_lifecycle_host', 'workers'):
    check_settings((session / (name + '.rs')).read_text())
for setting in ['options: ExecutionOptions', 'options.interpreter_fusion', 'budget = OBSERVATION_POLL']:
    try:
        check_settings(setting)
    except AssertionError:
        continue
    raise AssertionError(('missed backend-specific setting', setting))

# A resident user entry borrows its current mm. Reconstructing a standalone
# execution, borrowing an interpreter poll or parking a host thread is invalid.
def check_resident(source):
    forbidden = re.search(
        r'\b(?:MemoryPause|POLL_INSTRUCTIONS|run_parallel|run_scheduled\w*|'
        r'parallel_view|commit_parallel|QUIESCED|PARKABLE)\b', production(source))
    assert not forbidden, ('resident CPU requests a hosted operation', forbidden[0])

# Each architecture has precisely one boot crate, tied to the original
# resident Session. Keep archived input decoders independent of boot code.
def check_boot_roots(sources):
    entries = {name for name, src in sources.items() if re.search(r'#!\[no_main\]', src)}
    assert entries == {'aarch64/session/main.rs', 'amd64/session/main.rs'}, entries
    for name in entries:
        assert '../../common/session.rs' in sources[name], name
    assert re.search(r'\bsession\s*\.\s*run_with_policy\s*\(', sources['common/session.rs'])
    assert 'trames_session::' in sources['common/launch.rs']

guest = root / 'guest'
sources = {p.relative_to(guest).as_posix(): p.read_text() for p in guest.rglob('*.rs')}
check_boot_roots(sources)
try:
    check_boot_roots({**sources, 'amd64/main.rs': '#![no_main]'})
except AssertionError:
    pass
else:
    raise AssertionError('second guest kernel accepted')

check_resident((root / 'guest/common/cpu.rs').read_text())
for operation in ['memory.parallel_view(registry)', 'control.claim(POLL_INSTRUCTIONS)',
                  'cpu.run_scheduled_memory_pause(engine)', 'dyn MemoryPause']:
    try:
        check_resident('fn run() { ' + operation + '; }')
    except AssertionError:
        continue
    raise AssertionError(('missed resident entry violation', operation))
print('Host execution verified: one bootstrap, live-only execution interface, no host CPU loop or stopped callback')
