# SPDX-License-Identifier: GPL-3.0-or-later
"""Run inside a multi-vCPU Linux guest with python3, no display required.

Wayland clients and the compositor can race while mapping the same buffer.
Dropping each mapping forces the next one through offset registration.
"""
import errno
import mmap
import os
import threading
from concurrent.futures import ThreadPoolExecutor


def main():
    fd = os.memfd_create("wayland-shm")
    stop = threading.Event()
    started = threading.Event()
    page = bytes(mmap.PAGESIZE)

    def writer():
        while not stop.is_set():
            if os.pwrite(fd, page, 0) != len(page):
                raise RuntimeError("short write")
            started.set()

    try:
        os.ftruncate(fd, len(page))
        failures = 0
        with ThreadPoolExecutor(max_workers=1) as pool:
            worker = pool.submit(writer)
            try:
                if not started.wait(5):
                    raise TimeoutError("writer did not start")
                for _ in range(10000):
                    try:
                        mmap.mmap(fd, len(page), flags=mmap.MAP_SHARED).close()
                    except OSError as error:
                        if error.errno != errno.EAGAIN:
                            raise
                        failures += 1
            finally:
                stop.set()
                worker.result()
        if failures:
            raise RuntimeError(f"{failures}/10000 mmap calls leaked EAGAIN")
        print("10000 shared mappings passed")
    finally:
        os.close(fd)


if __name__ == "__main__":
    main()
