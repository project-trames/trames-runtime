# SPDX-License-Identifier: GPL-3.0-or-later
"""Original distro Python: threads, fork, mmap, xattrs, splice, SQLite and asyncio sockets."""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import hashlib
import errno
import mmap
import multiprocessing
import os
from pathlib import Path
import platform
import sqlite3
import shutil
import subprocess
import tempfile


def child(connection):
    connection.send((platform.machine(), os.getpid()))
    connection.close()


async def sockets():
    async def echo(reader, writer):
        data = await reader.readexactly(4)
        writer.write(data.upper())
        await writer.drain()
        writer.close()
        await writer.wait_closed()

    server = await asyncio.start_server(echo, '127.0.0.1', 0)
    async with server:
        port = server.sockets[0].getsockname()[1]
        reader, writer = await asyncio.open_connection('127.0.0.1', port)
        writer.write(b'echo')
        await writer.drain()
        assert await reader.readexactly(4) == b'ECHO'
        writer.close()
        await writer.wait_closed()


if __name__ == '__main__':
    assert platform.machine() == 'x86_64'
    assert subprocess.check_output(['/bin/sh', '-ec', 'printf python-child']) == b'python-child'
    with ThreadPoolExecutor(max_workers=4) as pool:
        actual = list(pool.map(lambda n: hashlib.sha256(bytes([n]) * 4096).hexdigest(), range(8)))
    assert actual == [hashlib.sha256(bytes([n]) * 4096).hexdigest() for n in range(8)]
    context = multiprocessing.get_context('fork')
    receiver, sender = context.Pipe(duplex=False)
    process = context.Process(target=child, args=(sender,))
    process.start()
    sender.close()
    assert receiver.poll(10), 'forked process must wake the pipe reader'
    architecture, pid = receiver.recv()
    receiver.close()
    process.join(10)
    assert architecture == 'x86_64' and pid != os.getpid() and process.exitcode == 0
    with tempfile.TemporaryDirectory(prefix='native-python-') as directory:
        path = Path(directory) / 'mapped'
        with path.open('w+b') as file:
            file.truncate(4096)
            with mmap.mmap(file.fileno(), 4096) as region:
                region[2048:2054] = b'native'
                region.flush()
        assert path.read_bytes()[2048:2054] == b'native'
        spliced = Path(directory) / 'spliced'
        read_end, write_end = os.pipe()
        try:
            with path.open('rb') as source, spliced.open('wb') as destination:
                while True:
                    count = os.splice(source.fileno(), write_end, 4096)
                    if count == 0:
                        break
                    while count:
                        copied_count = os.splice(read_end, destination.fileno(), count)
                        assert copied_count > 0
                        count -= copied_count
            assert spliced.read_bytes() == path.read_bytes()
        finally:
            os.close(read_end)
            os.close(write_end)
        attribute = 'user.trames'
        value = b'preserve\0metadata'
        os.setxattr(path, attribute, value, os.XATTR_CREATE)
        assert os.getxattr(path, attribute) == value
        assert attribute in os.listxattr(path)
        copied = Path(directory) / 'python-copy'
        shutil.copy2(path, copied)
        assert os.getxattr(copied, attribute) == value
        coreutils = Path(directory) / 'coreutils-copy'
        subprocess.run(['/bin/cp', '--preserve=xattr', str(path), str(coreutils)], check=True)
        assert os.getxattr(coreutils, attribute) == value
        symlink = Path(directory) / 'symlink'
        symlink.symlink_to(path.name)
        assert os.getxattr(symlink, attribute) == value
        try:
            os.getxattr(symlink, attribute, follow_symlinks=False)
        except OSError as error:
            assert error.errno == errno.ENODATA
        else:
            raise AssertionError('nofollow xattr must not read the target')
        with copied.open('rb') as file:
            copied.unlink()
            assert os.getxattr(file.fileno(), attribute) == value
            os.removexattr(file.fileno(), attribute)
        with sqlite3.connect(str(Path(directory) / 'test.db')) as database:
            database.execute('create table records (id integer primary key, value text)')
            database.executemany('insert into records(value) values (?)', [('one',), ('two',)])
            database.commit()
            assert database.execute('select value from records order by id').fetchall() == [('one',), ('two',)]
    asyncio.run(asyncio.wait_for(sockets(), 10))
    print('python-amd64 ok', flush=True)
