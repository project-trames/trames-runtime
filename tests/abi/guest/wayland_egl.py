#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the installed Wayland EGL and GLES stack inside a running session.

Uses the application's existing loader configuration. A surfaceless context
avoids any dependency on window size, desktop scaling or frame callbacks.
"""
import ctypes as c

P, I, U, S = c.c_void_p, c.c_int, c.c_uint, c.c_char_p


def function(lib, name, result, *args):
    f = getattr(lib, name)
    f.argtypes = args
    f.restype = result
    return f


def draw(egl):
    address = function(egl, 'eglGetProcAddress', P, S)

    def gl(name, result, *args):
        ptr = address(name.encode())
        if not ptr:
            raise RuntimeError(name)
        return c.CFUNCTYPE(result, *args)(ptr)

    string = gl('glGetString', S, U)
    print('renderer', string(0x1F01), string(0x1F02), flush=True)
    # One RGBA8 renderbuffer. The readback covers both cleared and shaded pixels.
    fbo, color = U(), U()
    gl('glGenFramebuffers', None, I, P)(1, c.byref(fbo))
    gl('glBindFramebuffer', None, U, U)(0x8D40, fbo)
    gl('glGenRenderbuffers', None, I, P)(1, c.byref(color))
    gl('glBindRenderbuffer', None, U, U)(0x8D41, color)
    gl('glRenderbufferStorage', None, U, U, I, I)(0x8D41, 0x8058, 16, 16)
    gl('glFramebufferRenderbuffer', None, U, U, U, U)(0x8D40, 0x8CE0, 0x8D41, color)
    if gl('glCheckFramebufferStatus', U, U)(0x8D40) != 0x8CD5:
        raise RuntimeError('incomplete framebuffer')
    gl('glViewport', None, I, I, I, I)(0, 0, 16, 16)
    gl('glClearColor', None, *([c.c_float] * 4))(1, 0, 0, 1)
    gl('glClear', None, U)(0x4000)

    program = gl('glCreateProgram', U)()
    status = I()
    for stage, source in (
        (0x8B31, b'#version 300 es\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.-1.,0.,1.);}'),
        (0x8B30, b'#version 300 es\nprecision mediump float;out vec4 color;void main(){color=vec4(0.,1.,0.,1.);}'),
    ):
        shader = gl('glCreateShader', U, U)(stage)
        gl('glShaderSource', None, U, I, P, P)(shader, 1, c.byref(S(source)), None)
        gl('glCompileShader', None, U)(shader)
        gl('glGetShaderiv', None, U, U, P)(shader, 0x8B81, c.byref(status))
        if not status.value:
            raise RuntimeError(f'shader compilation failed {stage:#x}')
        gl('glAttachShader', None, U, U)(program, shader)
    gl('glLinkProgram', None, U)(program)
    gl('glGetProgramiv', None, U, U, P)(program, 0x8B82, c.byref(status))
    if not status.value:
        raise RuntimeError('link failed')
    gl('glUseProgram', None, U)(program)
    gl('glEnable', None, U)(0x0C11)
    gl('glScissor', None, I, I, I, I)(0, 0, 8, 16)
    gl('glDrawArrays', None, U, I, I)(4, 0, 3)
    pixels = (c.c_ubyte * 1024)()
    gl('glReadPixels', None, I, I, I, I, U, U, P)(0, 0, 16, 16, 0x1908, 0x1401, pixels)
    err = gl('glGetError', U)()
    row = bytes([0, 255, 0, 255] * 8 + [255, 0, 0, 255] * 8)
    if err or bytes(pixels) != row * 16:
        raise RuntimeError(f'pixel mismatch, GL error {err:#x}, first row {bytes(pixels[:64]).hex()}')
    print('GLES draw and readback passed, 256 pixels', flush=True)
    gl('glDisable', None, U)(0x0C11)  # clear the entire target after the scissored draw
    pack_readback(gl)


def pack_readback(gl):
    """Check successive GPU writes to one pack buffer, including deferred mapping."""
    pack = 0x88EB  # GL_PIXEL_PACK_BUFFER
    size = 16 * 16 * 4
    buffer = U()
    gl('glGenBuffers', None, I, P)(1, c.byref(buffer))
    bind = gl('glBindBuffer', None, U, U)
    bind(pack, buffer)
    clear_color = gl('glClearColor', None, *([c.c_float] * 4))
    clear = gl('glClear', None, U)
    read = gl('glReadPixels', None, I, I, I, I, U, U, P)
    finish = gl('glFinish', None)
    map_range = gl('glMapBufferRange', P, U, c.c_ssize_t, c.c_ssize_t, U)
    unmap = gl('glUnmapBuffer', c.c_ubyte, U)
    error = gl('glGetError', U)
    try:
        gl('glBufferData', None, U, c.c_ssize_t, P, U)(pack, size, None, 0x88E1)
        for frame, rgba in enumerate(((1, 0, 0, 1), (0, 1, 0, 1), (0, 0, 1, 1), (1, 1, 0, 1))):
            clear_color(*rgba)
            clear(0x4000)
            finish()
            read(0, 0, 16, 16, 0x1908, 0x1401, None)
            finish()
            if frame == 2:
                continue  # overwrite a complete frame before the CPU reads it
            address = map_range(pack, 0, size, 1)  # GL_MAP_READ_BIT
            if not address:
                raise RuntimeError(f'pack buffer mapping failed, GL error {error():#x}')
            pixels = c.string_at(address, size)
            valid = unmap(pack)
            err = error()
            if not valid or err or pixels != bytes(v * 255 for v in rgba) * 256:
                raise RuntimeError(f'pack frame {frame} mismatch, GL error {err:#x}, first pixel {pixels[:4].hex()}')
    finally:
        bind(pack, 0)
        gl('glDeleteBuffers', None, I, P)(1, c.byref(buffer))
    print('GLES pack readback passed, 4 frames', flush=True)


def main():
    wayland = c.CDLL('libwayland-client.so.0')
    egl = c.CDLL('libEGL.so.1')

    def require(value, name):
        if not value:
            err = function(egl, 'eglGetError', I)()
            raise RuntimeError(f'{name} failed with EGL error {err:#x}')
        return value

    server = function(wayland, 'wl_display_connect', P, S)(None)
    if not server:
        raise RuntimeError('Wayland unavailable')
    display, context = None, None
    try:
        display = require(function(egl, 'eglGetDisplay', P, P)(server), 'display')
        major, minor = I(), I()
        init = function(egl, 'eglInitialize', I, P, P, P)
        require(init(display, c.byref(major), c.byref(minor)), 'initialize')
        print('EGL', major.value, minor.value, function(egl, 'eglQueryString', S, P, I)(display, 0x3053), flush=True)
        config, count = P(), I()
        attrs = (I * 5)(0x3033, 4, 0x3040, 0x40, 0x3038)
        choose = function(egl, 'eglChooseConfig', I, P, P, P, I, P)
        require(choose(display, attrs, c.byref(config), 1, c.byref(count)) and count.value, 'config')
        create = function(egl, 'eglCreateContext', P, P, P, P, P)
        context = require(create(display, config, None, (I * 3)(0x3098, 3, 0x3038)), 'context')
        current = function(egl, 'eglMakeCurrent', I, P, P, P, P)
        require(current(display, None, None, context), 'current')
        draw(egl)
    finally:
        if context:
            current(display, None, None, None)
            function(egl, 'eglDestroyContext', I, P, P)(display, context)
        if display:
            function(egl, 'eglTerminate', I, P)(display)
        function(wayland, 'wl_display_disconnect', None, P)(server)


if __name__ == '__main__':
    main()
