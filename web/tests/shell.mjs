// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise the actual embedded images and Wasm without a browser or npm.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";

const dir = process.argv[2] || fileURLToPath(new URL("../../target/web", import.meta.url));
for (const name of ["Trames", "Alpine"]) {
  const html = readFileSync(join(dir, name + ".html"), "utf8");
  function asset(id) {
    const tag = '<script id="' + id + '" type="application/octet-stream">';
    const data = html.split(tag)[1].split("</script>")[0];
    return Buffer.from(data, "base64");
  }
  const guest = name === "Alpine" ? gunzipSync(asset("guest")) : asset("guest");
  let vm, entries, elapsed = 0;
  const view = (ptr, n) => new Uint8Array(vm.memory.buffer, ptr, n);
  const {instance} = await WebAssembly.instantiate(asset("runtime"), {env:{
    monotonic_ms: () => elapsed + performance.now(),
    wall_ms: () => Date.now(),
    random_fill(ptr, n) {
      crypto.getRandomValues(view(ptr, n));
      return 1;
    },
    home_file(ptr, len, data, size, mode, stamp) {
      entries.push({path:Buffer.from(view(ptr, len)).toString(),
        bytes:Buffer.from(view(data, size)), mode, stamp});
    }
  }});
  vm = instance.exports;

  function start() {
    const ptr = vm.reserve(guest.length);
    assert.ok(ptr);
    view(ptr, guest.length).set(guest);
    assert.equal(vm.start(guest.length, 120, 30), 0);
  }
  function restore({path, bytes, mode, stamp}) {
    const key = Buffer.from(path);
    const size = key.length + bytes.length;
    view(vm.reserve(size), size).set(Buffer.concat([key, bytes]));
    return vm.restore_file(key.length, bytes.length, mode, stamp);
  }
  function run(input, expected = -1) {
    if (input) {
      const bytes = Buffer.from(input);
      view(vm.input_ptr(), bytes.length).set(bytes);
      vm.send(bytes.length);
    }
    const chunks = [];
    for (let i = 0; i < 1500; i++) {
      const status = vm.pump();
      const len = vm.output_len();
      if (len) {
        chunks.push(Buffer.from(view(vm.output_ptr(), len)));
        vm.drain();
      }
      if (status === 0) continue;
      // ash may briefly poll the terminal. Advance short waits deterministically.
      if (status > 0 && status < 1000) {
        elapsed += status;
        continue;
      }
      const output = Buffer.concat(chunks).toString().replaceAll("\r", "");
      assert.doesNotMatch(output, /Trames: pid /);
      if (expected === "timer") assert.ok(status > 0, output);
      else assert.equal(status, expected, output);
      return output;
    }
    assert.fail("Guest did not yield for " + input);
  }
  const check = (cmd, re) => assert.match(run(cmd + "\r"), re);
  start();
  assert.match(run(), /trames:~ #/);
  assert.ok(vm.instructions() > 0 && vm.syscalls() > 0);
  vm.resize(101, 29);
  check("stty size", /\n29 101\n/);
  check("pwd; uname -m", /\n\/home\/demo\naarch64\n/);
  check("seq 1 100 | wc -l", /\n\s*100\n/);
  check("./demo.sh", /\nHello from aarch64\n\s*3 blue\n\s*2 green\n\s*1 red\n/);
  check('x=top; (x=child; echo "$x"); echo "$x"', /\nchild\ntop\n/);
  check("mkdir -p notes/web && echo 第一 > notes/web/file && echo two >> notes/web/file && cat notes/web/file", /\n第一\ntwo\n/);
  check("mv notes/web/file notes/web/test; ln -s notes/web/test latest; cat latest", /\n第一\ntwo\n/);
  check("echo temporary > /tmp/probe; cat /tmp/probe", /\ntemporary\n/);
  check("cat /proc/1/cmdline; echo", /\n\/bin\/sh\x00-i\x00\n/);
  check("ps", /\n\s*1\s+root\s+\S+\s+\/bin\/sh -i\n/);
  check("free; df -h", /Mem:\s+65536[\s\S]*trames\s+32\.0M/);
  // Exercise the actual BusyBox applet in both images, including noncanonical
  // keystrokes and the timer path while the shell waits for the foreground job.
  const cpu = () => {
    const text = run("cat /proc/stat\r");
    const line = text.match(/^cpu +(.+)$/m)[1];
    assert.equal(text.match(/^cpu0 +(.+)$/m)[1], line);
    return line.split(/ +/).map(Number);
  };
  const before = cpu();
  const first = run("top -d 2\r", "timer");
  assert.match(first, /Mem:.*free[\s\S]*CPU:.*idle[\s\S]*Load average:.*1\/2/);
  assert.match(first, /\n\s*1\s+0\s+root\s+S\s+[1-9]\d+.*\/bin\/sh -i/);
  const pid = first.match(/\n\s*(\d+)\s+1\s+root\s+R\s+[1-9]\d+.*top -d 2/)[1];
  const epoch = vm.fs_epoch();
  elapsed += 2100;
  assert.match(run("", "timer"), /CPU:[\s\S]*COMMAND[\s\S]*top -d 2/);
  assert.equal(vm.fs_epoch(), epoch, "refreshing top must not dirty storage");
  assert.match(run("q"), /trames:~ #/);
  check("test ! -e /proc/" + pid + "/task && echo reaped", /\nreaped\n/);
  const after = cpu();
  assert.ok(after[0] >= before[0] && after[3] >= before[3] + 200);
  check("top -b -n 1 -H", /PID.*COMMAND[\s\S]*\/bin\/sh -i/);
  check("top -b -n 1 -m", /anon:[1-9]\d* map:[1-9]\d*[\s\S]*RSS.*STACK[\s\S]*\/bin\/sh -i/);
  assert.match(run("top\r", "timer"), /Load average:/);
  assert.match(run("\x03"), /trames:~ #/);
  check("echo restored", /\nrestored\n/);
  if (name === "Alpine") {
    check("cat /etc/os-release", /\nID=alpine\n/);
    check("ldd /sbin/apk", /\/lib\/ld-musl-aarch64\.so\.1[\s\S]*libapk\.so/);
    check("apk --version", /\napk-tools .*compiled for aarch64/);
    check("apk --no-network --repositories-file /dev/null info", /\nbusybox\n/);
  }
  run("sleep 60\r", "timer");
  assert.match(run("\x03"), /trames:~ #/);
  check("echo resumed", /\nresumed\n/);

  entries = [];
  vm.visit_home();
  assert.ok(entries.some(f => f.path === "notes/web/test"));
  assert.ok(!entries.some(f => f.path.includes("probe") || f.path.startsWith("/")));
  run("exit 7\r", -2);
  assert.equal(vm.status(), 7 << 8);
  start();
  check("test ! -e latest && test ! -e /tmp/probe && echo fresh", /\nfresh\n/);
  start();
  vm.empty_home();
  const test = entries.find(f => f.path === "notes/web/test");
  assert.equal(restore({...test, path:"../test"}), 22);
  assert.equal(restore({...test, path:"/tmp/probe"}), 22);
  for (const file of entries) assert.equal(restore(file), 0, file.path);
  assert.match(run(), /trames:~ #/);
  check("test ! -e /tmp/probe && cat latest", /\n第一\ntwo\n/);
  check("rm latest; test ! -e latest && echo removed", /\nremoved\n/);
  entries = [];
  vm.visit_home();
  assert.ok(!entries.some(f => f.path === "latest"));
  run("exit\r", -2);
  console.log(name + " shell, interruption, home round trip and clean reset passed");
}
