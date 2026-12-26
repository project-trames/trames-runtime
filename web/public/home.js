// SPDX-License-Identifier: GPL-3.0-or-later
// A single IndexedDB transaction publishes the changed files, removals and
// revision. A second tab may read the same snapshot but cannot overwrite it.
let db, revision = 0, persistent = false, savedEpoch = 0, storageError = "";
let known = new Map(), enumerating, dirty, committing = false;
const decoder = new TextDecoder("utf-8", {fatal: true});

function storageStatus(busy = false) {
  postMessage({type:"storage", persistent, busy, error:storageError, files:known.size});
}
function openHome(name) {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open("trames-web-" + name + "-v1", 1);
    req.onupgradeneeded = () => req.result.createObjectStore("home");
    req.onerror = () => reject(req.error);
    req.onblocked = () => reject(Error("数据库被其他标签页占用"));
    req.onsuccess = () => {
      db = req.result;
      db.onversionchange = () => db.close();
      const tx = db.transaction("home", "readonly");
      const read = tx.objectStore("home").getAll();
      tx.onabort = () => reject(tx.error);
      tx.oncomplete = () => resolve(read.result);
    };
  });
}

// Called synchronously by the Rust home visitor. Never hold a view into Wasm
// across a return to the scheduler or memory growth.
function homeFile(ptr, size, bytes, len, mode, stamp, version) {
  const name = decoder.decode(view(ptr, size));
  enumerating.set(name, version);
  if (known.get(name) !== null && known.get(name) !== version) {
    dirty.push({name, mode, stamp, content:view(bytes, len).slice()});
  }
}

async function restoreHome(name) {
  const list = await openHome(name);
  const meta = list.find(record => record.name === "");
  revision = meta?.revision || 0;
  if (!meta?.active) return;
  vm.empty_home();
  const encode = new TextEncoder();
  // getAll returns primary key order. Parent directories precede children.
  for (const file of list) {
    if (file.name === "") continue;
    if (typeof file.name !== "string" || !(file.content instanceof Uint8Array)) throw Error("主目录记录损坏");
    const key = encode.encode(file.name);
    const size = key.length + file.content.length;
    const ptr = vm.reserve(size);
    if (!ptr) throw Error("主目录文件过大");
    const buffer = view(ptr, size);
    buffer.set(key);
    buffer.set(file.content, key.length);
    const err = vm.restore_file(key.length, file.content.length, file.mode, file.stamp);
    if (err) throw Error("恢复主目录失败 (" + err + ")");
  }
  enumerating = new Map();
  dirty = [];
  // Establish version identities without copying the restored bytes.
  for (const file of list) if (file.name) known.set(file.name, null);
  vm.visit_home();
  known = enumerating;
  enumerating = dirty = null;
  persistent = true;
}

function commit(active, next, updates) {
  return new Promise((resolve, reject) => {
    const tx = db.transaction("home","readwrite");
    const table = tx.objectStore("home");
    const read = table.get("");
    let conflict = false;
    tx.onabort = () => reject(conflict ? Error("另一个标签页已更新主目录，请刷新") : tx.error);
    tx.oncomplete = resolve;
    read.onsuccess = () => {
      if ((read.result?.revision || 0) !== revision) {
        conflict = true;
        tx.abort();
        return;
      }
      if (!active) table.clear();
      else {
        for (const name of known.keys()) if (!next.has(name)) table.delete(name);
        for (const item of updates) table.put(item, item.name);
      }
      table.put({name:"",active,revision:revision+1},"");
    };
  });
}

async function saveHome(active = persistent, force = false) {
  if (committing || storageError || !db || (!force && (!persistent || vm.fs_epoch() === savedEpoch))) return;
  committing = true;
  try {
    const epoch = vm.fs_epoch();
    enumerating = new Map();
    dirty = [];
    if (active) vm.visit_home();
    if (force || dirty.length || enumerating.size !== known.size) {
      storageStatus(true);
      await commit(active, enumerating, dirty);
      revision++;
      known = enumerating;
      persistent = active;
    }
    savedEpoch = epoch;
  } catch (err) {
    storageError = "未保存 · " + (err?.message || String(err));
  } finally {
    enumerating = dirty = null;
    committing = false;
    storageStatus();
    if (!storageError && persistent && vm.fs_epoch() !== savedEpoch) void saveHome();
  }
}
