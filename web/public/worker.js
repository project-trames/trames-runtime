// SPDX-License-Identifier: GPL-3.0-or-later
// One worker, one address-space budget. Return to the event loop after
// bounded slices. Do not poll when every guest task is waiting for input.
let vm, timer, booting = true, initialized = false, latestSize, lastSync = 0, queued = false, waiting = false, stopped = false;
const wake = new MessageChannel();
wake.port1.onmessage = () => {
  queued = false;
  if (!waiting && !stopped) run();
};
function schedule() {
  clearTimeout(timer);
  if (!queued && !waiting && !stopped) {
    queued = true;
    wake.port2.postMessage(null);
  }
}
function view(ptr, length) {
  return new Uint8Array(vm.memory.buffer, ptr, length);
}
function error(err) {
  stopped = true;
  postMessage({type: "error", message: String(err)});
}
function run() {
  try {
    const result = vm.pump();
    const length = vm.output_len();
    if (booting && result === -2) throw Error("Shell exited before reading input");
    if (booting && result === -1) {
      booting = false;
      stage("就绪", "进入 /bin/sh", 100);
    }
    if (!booting && (result !== 0 || performance.now() - lastSync > 500)) {
      lastSync = performance.now();
      void saveHome();
    }
    if (length || result !== 0) {
      const bytes = view(vm.output_ptr(), length).slice();
      vm.drain();
      stopped = result === -2;
      // Bound the queue even for yes or cat /dev/zero. Input can still
      // interrupt a foreground command while xterm renders this batch.
      waiting = result === 0;
      postMessage({type: "output", bytes, result, status: vm.status(),
        steps: vm.instructions(), calls: vm.syscalls(), ack: waiting}, [bytes.buffer]);
    }
    if (result === 0) schedule();
    else if (result > 0) timer = setTimeout(schedule, result);
  } catch (err) { error(err); }
}

const mib = bytes => (bytes / 1048576).toFixed(2) + " MiB";
let clock;
function stage(label, detail, percent) {
  postMessage({type:"stage", label, detail, percent, ms:Math.round(performance.now() - clock)});
}
async function inflate(image) {
  const chunks = [];
  let total = 0;
  const stream = new Blob([image]).stream().pipeThrough(new DecompressionStream("gzip"));
  const reader = stream.getReader();
  for (;;) {
    const {done,value} = await reader.read();
    if (done) break;
    total += value.length;
    if (total > 12 * 1024 * 1024) throw Error("Alpine archive too large");
    chunks.push(value);
  }
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.length;
  }
  return bytes;
}
function decode(text) {
  if (Uint8Array.fromBase64) return Uint8Array.fromBase64(text);
  const raw = atob(text);
  const bytes = new Uint8Array(raw.length);
  for (let i = 0; i < bytes.length; i++) bytes[i] = raw.charCodeAt(i);
  return bytes;
}
async function boot(data) {
  clock = performance.now();
  stage("初始化解释器", "Trames · WebAssembly", 5);
  const wasm = decode(data.wasm);
  const {instance} = await WebAssembly.instantiate(wasm, {env: {
    monotonic_ms: () => performance.now(),
    wall_ms: () => Date.now(),
    home_file: homeFile,
    random_fill: (ptr, len) => {
      crypto.getRandomValues(view(ptr, len));
      return 1;
    }
  }});
  vm = instance.exports;
  stage("解释器就绪", "AArch64 · " + mib(wasm.length), 20);
  const image = decode(data.image);
  const alpine = data.flavor === "alpine";
  if (alpine) stage("解压 Alpine 根文件系统", "minirootfs · " + mib(image.length), 35);
  const guest = alpine ? await inflate(image) : image;
  stage(alpine ? "挂载根文件系统" : "加载静态 BusyBox", mib(guest.length), 60);
  function start() {
    const ptr = vm.reserve(guest.length);
    if (!ptr) throw Error("Guest image too large");
    view(ptr, guest.length).set(guest);
    const errno = vm.start(guest.length, data.cols, data.rows);
    if (errno) throw Error("Guest load failed (" + errno + ")");
  }
  start();
  stage("文件系统就绪", vm.file_count() + " 个节点", 75);
  try {
    await restoreHome(data.flavor);
  } catch (err) {
    // A failed restore never leaves a half-mounted home or overwrites the
    // old revision. Continue with a pristine, temporary session.
    storageError = "浏览器存储不可用，已切换到临时会话 · " + (err?.message || String(err));
    start();
  }
  savedEpoch = vm.fs_epoch();
  vm.reserve(65536);
  if (latestSize) vm.resize(latestSize.cols, latestSize.rows);
  storageStatus();
  stage("主目录就绪", persistent ? "IndexedDB · " + known.size + " 项" : "临时内存", 85);
  stage(alpine ? "启动 musl 和 ash" : "启动 ash", "/bin/sh -i", 95);
  initialized = true;
  schedule();
}

onmessage = async ({data}) => {
  try {
    if (data.type === "init") return await boot(data);
    if (data.type === "resize") latestSize = data;
    if (!initialized) return;
    if (data.type === "store") return await saveHome(data.active, true);
    if (stopped) return;
    if (data.type === "input") {
      const bytes = new TextEncoder().encode(data.text);
      if (bytes.length > 65536) throw Error("Input too large");
      view(vm.input_ptr(), bytes.length).set(bytes);
      vm.send(bytes.length);
    } else if (data.type === "resize") vm.resize(data.cols, data.rows);
    else if (data.type === "ack") waiting = false;
    schedule();
  } catch (err) { error(err); }
};
