// SPDX-License-Identifier: GPL-3.0-or-later
(() => {
  const $ = id => document.getElementById(id);
  const workerURL = URL.createObjectURL(new Blob([$("worker").textContent], {type:"text/javascript"}));
  const media = matchMedia("(max-width: 600px)");
  const number = new Intl.NumberFormat("en-US");
  let term, fit, worker, ready, closed, persistent, saving, unavailable;
  const flavor = document.documentElement.dataset.flavor;
  function storage(data) {
    persistent = data.persistent;
    saving = data.busy;
    unavailable = data.error;
    $("storage").disabled = saving || !ready;
    $("reset").disabled = saving;
    $("storage").classList.toggle("stored", persistent && !unavailable);
    $("storage-label").textContent = unavailable ? "存储异常" : saving ? "保存中…" : persistent ? "主目录已保存" : "临时存储";
    $("note").textContent = unavailable || (persistent
      ? "已保存主目录 ~/ 和命令历史。刷新或重置后，其他目录的改动会清空。"
      : "仅在当前页面运行，刷新或重置后，文件和历史记录都会清空。");
    $("reset-note").textContent = persistent
      ? "会话将重新启动，主目录将从浏览器恢复，其他改动都会清空。"
      : "当前会话里的文件和历史记录都会清空。";
  }
  function stage(data) {
    $("boot-title").textContent = data.label;
    $("boot-detail").textContent = data.detail;
    $("progress").value = data.percent;
    // Keep a short record visible even when boot takes only a few frames.
    // Full timings remain available from the status bar.
    if (term.rows >= 10 && [20, 75, 85].includes(data.percent)) {
      const mark = "\x1b[32m✓\x1b[0m ";
      const summary = data.percent === 20 ? "Trames WASM · " + data.detail
        : data.percent === 75 ? "Rootfs · " + data.detail
        : "Home · " + data.detail;
      term.writeln(mark + "\x1b[90m" + summary + "  (" + data.ms + " ms)\x1b[0m");
      if (data.percent === 85) term.writeln("");
    }
    const li = document.createElement("li");
    for (const text of [data.ms + " ms", data.label, data.detail]) {
      const item = document.createElement("span");
      item.textContent = text;
      li.append(item);
    }
    $("stages").append(li);
    $("timeline").disabled = false;
    $("timeline").textContent = data.percent === 100 ? "启动 " + data.ms + " ms" : "启动中";
    if (data.percent === 100) {
      $("boot").hidden = true;
      ready = true;
      $("storage").disabled = saving;
      state("本地运行中",true);
    }
  }
  function resize() {
    if (!term) return;
    term.options.fontSize = media.matches ? 13 : 15;
    fit.fit();
    $("size").textContent = term.cols + " × " + term.rows;
    worker?.postMessage({type:"resize", cols:term.cols, rows:term.rows});
  }
  function state(text, live) {
    $("state").textContent = text;
    $("light").classList.toggle("live", live);
  }
  function send(text) {
    if (!ready || closed) return;
    if (text.length > 65536 || new TextEncoder().encode(text).length > 65536) {
      state("粘贴内容超过 64 KiB", false);
      return;
    }
    worker.postMessage({type:"input", text});
  }
  function reset() {
    worker?.terminate();
    term?.dispose();
    $("screen").replaceChildren();
    state("正在启动", false);
    ready = closed = persistent = saving = false;
    unavailable = "";
    $("storage").disabled = $("timeline").disabled = true;
    $("timeline").textContent = "启动中";
    $("boot").hidden = false;
    $("progress").value = 1;
    $("boot-title").textContent = "加载 Trames Runtime";
    $("stages").replaceChildren();
    $("steps").textContent = $("calls").textContent = "0";
    term = new Terminal({
      cursorBlink: true, cursorStyle: "block", scrollback: 3000,
      fontFamily: '"SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace',
      fontSize: media.matches ? 13 : 15, lineHeight: 1.32,
      theme: {background:"#1d1a20",foreground:"#eee9e6",cursor:"#ffa972",
        cursorAccent:"#231b22",selectionBackground:"#735043",blue:"#88baff",
        brightBlue:"#8fc1ff",green:"#8dd7a5",brightGreen:"#a4dfb5",
        yellow:"#f9c987",brightYellow:"#ffd68d",cyan:"#86dbd7",
        brightCyan:"#9ae6db",red:"#ff887a",brightRed:"#ff9789",brightBlack:"#ada1ad"}
    });
    fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open($("screen"));
    term.onData(send);
    term.attachCustomKeyEventHandler(event => {
      if (event.key === "Escape" && document.body.classList.contains("focus")) {
        if (event.type === "keydown") expand();
        return false;
      }
      if (event.key === "c" && event.ctrlKey && term.hasSelection()) return false;
      return true;
    });
    term.focus();
    const current = worker = new Worker(workerURL);
    const fail = message => {
      if (worker !== current) return;
      closed = true;
      $("boot").hidden = true;
      $("reset").disabled = false;
      $("storage").disabled = true;
      current.terminate();
      state("运行出错，请重置", false);
      term.writeln("\r\n" + message);
    };
    current.onerror = event => fail(event.message || "无法启动 Web Worker");
    current.onmessage = ({data}) => {
      if (worker !== current) return;
      if (data.type === "error") { fail(data.message); return; }
      if (data.type === "stage") return stage(data);
      if (data.type === "storage") return storage(data);
      $("steps").textContent = number.format(data.steps);
      $("calls").textContent = number.format(data.calls);
      if (ready) state("本地运行中", true);
      term.write(data.bytes, () => {
        if (worker !== current) return;
        if (data.ack) current.postMessage({type:"ack"});
        if (data.result === -2) {
          closed = true;
          state("会话已结束", false);
          term.writeln("\r\n会话已结束，按 Enter 重新启动。");
        }
      });
    };
    term.onKey(({key}) => { if (closed && !saving && key === "\r") setTimeout(reset, 0); });
    resize();
    current.postMessage({type:"init", cols:term.cols, rows:term.rows, flavor,
      wasm:$("runtime").textContent, image:$("guest").textContent});
  }
  function expand() {
    const focus = document.body.classList.toggle("focus");
    $("expand").setAttribute("aria-pressed", String(focus));
    resize();
    term.focus();
  }
  $("expand").onclick = expand;
  $("clear").onclick = () => {term.clear(); term.focus();};
  $("interrupt").onclick = () => {send("\x03"); term.focus();};
  $("timeline").onclick = () => $("trace").showModal();
  $("trace").onclose = () => term.focus();
  $("storage").onclick = () => {
    $("store-title").textContent = unavailable ? "无法保存主目录" : persistent ? "删除浏览器里的主目录副本？" : "保存主目录？";
    $("store-info").textContent = unavailable || (persistent
      ? "删除后会停止自动保存。当前会话的文件仍可使用，刷新后不会恢复。"
      : "开启后会立即保存，并在后续命令执行后自动更新。下次打开时将恢复这些文件。");
    $("store-action").textContent = persistent ? "删除副本" : "开启保存";
    $("store-action").hidden = Boolean(unavailable);
    $("store-confirm").returnValue = "cancel";
    $("store-confirm").showModal();
  };
  $("store-confirm").onclose = () => {
    if ($("store-confirm").returnValue === "apply" && !saving && !unavailable) {
      $("storage").disabled = true;
      worker.postMessage({type:"store",active:!persistent});
    }
    term.focus();
  };
  $("help").onclick = () => $("guide").showModal();
  $("guide").onclose = () => term.focus();
  $("reset").onclick = () => {
    if (closed) {reset(); return;}
    $("confirm").returnValue = "cancel";
    $("confirm").showModal();
  };
  $("confirm").onclose = () => {
    if ($("confirm").returnValue === "reset") reset();
    else term.focus();
  };
  for (const button of document.querySelectorAll("#shortcuts button:not(#interrupt)")) {
    button.title = "填入命令，按 Enter 执行";
    button.onclick = () => {send("\x15" + button.textContent); term.focus();};
  }
  new ResizeObserver(resize).observe($("screen"));
  reset();
})();
