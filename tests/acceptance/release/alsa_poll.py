# SPDX-License-Identifier: GPL-3.0-or-later
"""Run inside a playback-enabled Linux guest. No samples are submitted."""
import ctypes as c
import select


class PollFD(c.Structure):
    _fields_ = [("fd", c.c_int), ("events", c.c_short), ("revents", c.c_short)]


def main():
    alsa = c.CDLL("libasound.so.2")
    pcm = c.c_void_p()

    def call(name, *args):
        result = getattr(alsa, "snd_pcm_" + name)(pcm, *args)
        if result < 0:
            raise RuntimeError(name, result)
        return result

    result = alsa.snd_pcm_open(c.byref(pcm), b"default", 0, 0)
    if result < 0:
        raise RuntimeError("open", result)
    try:
        # S16_LE, RW_INTERLEAVED, stereo. Like cubeb, poll before writing.
        call("set_params", 2, 3, 2, 48000, 1, 80000)
        for attempt in range(2):
            if attempt:
                call("drop")
                call("prepare")
            fd = PollFD()
            if call("poll_descriptors", c.byref(fd), 1) != 1:
                raise RuntimeError("expected one Trames PCM descriptor")
            poll = select.poll()
            poll.register(fd.fd, fd.events)
            events = poll.poll(500)
            if not events:
                raise RuntimeError("no initial playback event", attempt)
            fd.revents = events[0][1]
            ready = c.c_ushort()
            call("poll_descriptors_revents", c.byref(fd), 1, c.byref(ready))
            if not ready.value & select.POLLOUT:
                raise RuntimeError("playback not writable", ready.value)
        print("playback writable after open and reprepare")
    finally:
        call("close")


if __name__ == "__main__":
    main()
