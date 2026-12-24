/* EmbedPilot M5 Web GUI — zero external deps, all dynamic text rendered via textContent/DOM APIs (no HTML string injection). */
(function () {
  "use strict";

  var token = "";
  var sessionTokenStorageKey = "embedpilot_web_token";
  function readInitialToken() {
    var hash = window.location.hash || "";
    var m = hash.match(/(?:^#|&)token=([^&]+)/);
    if (m && m[1]) {
      try {
        return decodeURIComponent(m[1]);
      } catch (e) {
        return m[1];
      }
    }
    try {
      return window.sessionStorage.getItem(sessionTokenStorageKey) || "";
    } catch (e) {
      return "";
    }
  }
  token = readInitialToken();

  var state = {
    ws: null,
    wsBackoffMs: 800,
    wsReconnectTimer: null,
    wsConnected: false,
    activeTab: "overview",
    overview: null,
    sessions: [],
    globalSessionId: "",
    auditEntries: [],
    auditPaused: false,
    auditPending: [],
    diagnoses: [],
    selectedDiagnosisId: "",
    currentDiagnosis: null,
    diagnosesAutoFollow: true,
    sampleSummaries: [],
    activeSampleTaskId: "",
    liveSampleTaskId: "",
    sampleTaskMeta: {},
    sampleColumns: [],
    sampleRows: [],
    hiddenSeries: {},
    zoom: null,
    dragStartX: null,
    dragCurrentX: null,
    hoverX: null,
    logLines: [],
    logDroppedCount: 0,
    logMatchCount: 0
  };

  var COLORS = [
    "#58a6ff", "#3fb950", "#d29922", "#f778ba", "#bc8cff",
    "#ff7b72", "#39c5cf", "#e3b341", "#6cb6ff", "#7ee787"
  ];

  function $(id) {
    return document.getElementById(id);
  }

  function clearChildren(el) {
    while (el && el.firstChild) {
      el.removeChild(el.firstChild);
    }
  }

  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) {
      node.className = className;
    }
    if (text !== undefined && text !== null) {
      node.textContent = String(text);
    }
    return node;
  }

  function fmtHex(v, digits) {
    if (typeof v !== "number") {
      return "—";
    }
    return "0x" + (v >>> 0).toString(16).toUpperCase().padStart(digits || 8, "0");
  }

  function fmtMs(ms) {
    if (ms === null || ms === undefined) {
      return "—";
    }
    var sec = Math.floor(Number(ms) / 1000);
    var h = Math.floor(sec / 3600);
    var m = Math.floor((sec % 3600) / 60);
    var s = sec % 60;
    var out = (m < 10 ? "0" : "") + m + ":" + (s < 10 ? "0" : "") + s;
    if (h > 0) {
      out = h + "h " + out;
    }
    return out;
  }

  function fmtClock(tsMs) {
    var d = new Date(tsMs || Date.now());
    function pad(n, w) {
      return String(n).padStart(w || 2, "0");
    }
    return pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds()) + "." + pad(d.getMilliseconds(), 3);
  }

  function showToast(msg, isError) {
    var box = $("global-toast");
    box.className = isError ? "toast error" : "toast";
    box.textContent = msg;
    clearTimeout(showToast._timer);
    showToast._timer = setTimeout(function () {
      box.className = "toast hidden";
    }, isError ? 7000 : 4000);
  }

  function headersJson() {
    return {
      "Authorization": "Bearer " + token,
      "Content-Type": "application/json"
    };
  }

  function apiFetch(path, opts) {
    opts = opts || {};
    var hdrs = opts.headers || {};
    hdrs["Authorization"] = "Bearer " + token;
    opts.headers = hdrs;
    return fetch(path, opts).then(function (resp) {
      if (resp.status === 401) {
        showTokenBanner("令牌无效或已过期（daemon 重启后令牌会重新生成），请重新获取。");
      }
      var ct = resp.headers.get("Content-Type") || "";
      var p = ct.indexOf("json") >= 0 ? resp.json() : resp.text();
      return p.then(function (body) {
        if (!resp.ok) {
          var msg = "HTTP " + resp.status;
          if (body && typeof body === "object") {
            if (body.error && body.error.message) {
              msg = body.error.code + ": " + body.error.message;
            } else if (body.message) {
              msg = body.message;
            }
          }
          var err = new Error(msg);
          err.status = resp.status;
          err.body = body;
          throw err;
        }
        return body;
      });
    });
  }

  function showTokenBanner(msg) {
    if (msg) {
      $("token-error-msg").textContent = msg;
    }
    $("token-banner").className = "token-banner";
  }

  function hideTokenBanner() {
    $("token-banner").className = "token-banner hidden";
  }

  /* ---------------- WebSocket ---------------- */
  function wsUrl() {
    var proto = window.location.protocol === "https:" ? "wss://" : "ws://";
    return proto + window.location.host + "/ws?token=" + encodeURIComponent(token);
  }

  function setWsStatus(mode, label) {
    var dot = $("ws-dot");
    dot.className = "status-dot " + mode;
    $("ws-status-text").textContent = label;
  }

  function connectWs() {
    if (!token) {
      showTokenBanner("未在 URL 的 #token= 中读到令牌，请输入令牌后连接。");
      return;
    }
    if (state.ws) {
      try { state.ws.close(); } catch (e) { /* ignore */ }
    }
    setWsStatus("connecting", "连接中…");
    var ws;
    try {
      ws = new WebSocket(wsUrl());
    } catch (e) {
      scheduleReconnect();
      return;
    }
    state.ws = ws;
    ws.onopen = function () {
      state.wsConnected = true;
      state.wsBackoffMs = 800;
      setWsStatus("online", "已连接");
      hideTokenBanner();
      refreshAllOnConnect();
    };
    ws.onmessage = function (ev) {
      if (typeof ev.data !== "string") {
        return;
      }
      var msg;
      try {
        msg = JSON.parse(ev.data);
      } catch (e) {
        return;
      }
      handleEvent(msg);
    };
    ws.onclose = function () {
      state.wsConnected = false;
      setWsStatus("offline", "断开，重连中…");
      scheduleReconnect();
    };
    ws.onerror = function () {
      try { ws.close(); } catch (e) { /* ignore */ }
    };
  }

  function scheduleReconnect() {
    if (state.wsReconnectTimer) {
      return;
    }
    var delay = state.wsBackoffMs;
    state.wsBackoffMs = Math.min(state.wsBackoffMs * 1.6, 15000);
    state.wsReconnectTimer = setTimeout(function () {
      state.wsReconnectTimer = null;
      connectWs();
    }, delay);
  }

  function refreshAllOnConnect() {
    loadOverview().then(function () {
      if (state.activeTab === "audit") {
        loadAudit();
      }
      if (state.activeTab === "fault") {
        loadDiagnoses();
      }
      if (state.activeTab === "curves") {
        loadSampleSummaries(false);
      }
    });
    apiFetch("/api/samples").then(function (res) {
      state.sampleSummaries = res.samples || [];
      rebuildSampleTaskSelect();
    }).catch(function () {});
  }

  function handleEvent(msg) {
    var type = msg.type;
    if (type === "hello") {
      return;
    }
    if (type === "audit") {
      var entry = msg.entry && typeof msg.entry === "object" ? msg.entry : msg;
      if (state.auditPaused) {
        state.auditPending.unshift(entry);
        if (state.auditPending.length > 1000) {
          state.auditPending.length = 1000;
        }
        updateAuditPausedBadge();
      } else {
        state.auditEntries.unshift(entry);
        if (state.auditEntries.length > 1000) {
          state.auditEntries.length = 1000;
        }
        if (state.activeTab === "audit") {
          renderAuditTable();
        }
      }
      return;
    }
    if (type === "session") {
      if (msg.action === "daemon_shutdown") {
        setWsStatus("offline", "daemon 正在关闭");
        return;
      }
      scheduleOverviewRefresh();
      return;
    }
    if (type === "sample_progress") {
      var sid = msg.task_id;
      var prevLive = state.liveSampleTaskId;
      state.liveSampleTaskId = sid;
      if (!state.sampleTaskMeta[sid]) {
        state.sampleTaskMeta[sid] = { symbols: msg.symbols || [], samples: 0, running: true };
      }
      state.sampleTaskMeta[sid].running = true;
      state.sampleTaskMeta[sid].samples = msg.samples || 0;
      if (state.sampleColumns.length === 0 && Array.isArray(msg.symbols)) {
        state.sampleColumns = msg.symbols.slice();
      }
      if (state.activeTab === "curves" &&
          (!state.activeSampleTaskId || state.activeSampleTaskId === sid || prevLive === sid)) {
        if (!state.activeSampleTaskId || state.activeSampleTaskId === prevLive) {
          state.activeSampleTaskId = sid;
          var sel = $("sample-task-select");
          ensureOptionExists(sel, sid, formatSampleTaskLabel(sid));
          sel.value = sid;
        }
        if (Array.isArray(msg.batch)) {
          for (var i = 0; i < msg.batch.length; i++) {
            var r = msg.batch[i];
            if (Array.isArray(r)) {
              state.sampleRows.push(r);
            }
          }
          if (state.sampleRows.length > 50000) {
            state.sampleRows.splice(0, state.sampleRows.length - 50000);
          }
        }
        $("sample-status-line").textContent =
          "状态：采样进行中… task_id=" + sid + " 已采集 " + (msg.samples || state.sampleRows.length) + " 行";
        drawChart();
      } else {
        rebuildSampleTaskSelect();
      }
      return;
    }
    if (type === "sample_done") {
      var doneId = msg.task_id || (msg.summary && msg.summary.task_id);
      if (state.sampleTaskMeta[doneId]) {
        state.sampleTaskMeta[doneId].running = false;
      }
      $("sample-status-line").textContent = "状态：采样完成 task_id=" + doneId + "，正在加载完整 CSV 曲线…";
      loadSampleSummaries(false).then(function () {
        if (doneId) {
          selectSampleTask(doneId);
        }
      });
      return;
    }
    if (type === "log") {
      appendLogEvent(msg);
      return;
    }
    if (type === "diagnosis") {
      loadDiagnoses().then(function () {
        if (msg.id && (state.activeTab === "fault" || state.diagnosesAutoFollow || !state.selectedDiagnosisId)) {
          selectDiagnosis(msg.id);
        }
      });
      return;
    }
  }

  var overviewRefreshTimer = null;
  function scheduleOverviewRefresh() {
    if (overviewRefreshTimer) {
      return;
    }
    overviewRefreshTimer = setTimeout(function () {
      overviewRefreshTimer = null;
      loadOverview();
    }, 250);
  }

  /* ---------------- Tabs ---------------- */
  function switchTab(name) {
    state.activeTab = name;
    var btns = document.querySelectorAll(".tab-btn");
    for (var i = 0; i < btns.length; i++) {
      btns[i].className = btns[i].getAttribute("data-tab") === name ? "tab-btn active" : "tab-btn";
    }
    var panels = document.querySelectorAll(".tab-panel");
    for (var j = 0; j < panels.length; j++) {
      panels[j].className = panels[j].id === "tab-" + name ? "tab-panel active" : "tab-panel";
    }
    if (name === "overview") {
      loadOverview();
    } else if (name === "curves") {
      loadSampleSummaries(false);
      setTimeout(function () { resizeCanvas(); drawChart(); }, 20);
    } else if (name === "fault") {
      loadDiagnoses().then(function () {
        if (state.selectedDiagnosisId && !state.currentDiagnosis) {
          selectDiagnosis(state.selectedDiagnosisId);
        }
      });
    } else if (name === "audit") {
      loadAudit();
    }
  }

  /* ---------------- Overview ---------------- */
  function currentSessionRecord() {
    var sid = state.globalSessionId;
    if (sid) {
      for (var i = 0; i < state.sessions.length; i++) {
        if (state.sessions[i].session_id === sid) {
          return state.sessions[i];
        }
      }
    }
    if (state.sessions.length === 1) {
      return state.sessions[0];
    }
    return null;
  }

  function loadOverview() {
    return apiFetch("/api/overview").then(function (res) {
      state.overview = res;
      state.sessions = res.sessions || [];
      renderOverview();
    }).catch(function (err) {
      $("ov-daemon-state").textContent = "连接失败";
      $("ov-daemon-meta").textContent = err.message;
    });
  }

  function renderOverview() {
    var ov = state.overview;
    if (!ov) {
      return;
    }
    $("ov-daemon-state").textContent = ov.running ? "运行中 (正常)" : "未运行";
    $("ov-daemon-meta").textContent =
      "PID=" + (ov.pid || "—") + " | 版本=" + (ov.version || "—") + " | 运行时长 " + fmtMs(ov.uptime_ms);

    var rec = currentSessionRecord();
    var caps = rec && rec.capabilities ? rec.capabilities : null;
    if (rec) {
      $("ov-probe-serial").textContent = rec.probe_serial || "—";
      $("ov-probe-meta").textContent =
        "后端 " + (rec.backend || "—") +
        " | SWD " + (caps && caps.swd_frequency_hz ? (caps.swd_frequency_hz / 1e6).toFixed(2) + "MHz" : "—") +
        " | VTref " + (caps && caps.vtref_mv !== null && caps.vtref_mv !== undefined ? (caps.vtref_mv / 1000).toFixed(3) + "V" : "—");
      var t = rec.target || {};
      $("ov-target-part").textContent = t.part || "—";
      $("ov-target-meta").textContent =
        "Flash " + (t.flash_size ? (t.flash_size / 1024) + " KB" : "—") +
        " @ " + fmtHex(t.flash_base) + " | RAM " + (t.ram_size ? (t.ram_size / 1024) + " KB" : "—") +
        " | " + (t.architecture || t.cpu || "—");
      renderTracePills(caps ? caps.trace : null);
    } else {
      $("ov-probe-serial").textContent = "—";
      $("ov-probe-meta").textContent = state.sessions.length > 1 ? "存在多个会话，请在上方下拉框选择当前会话" : "暂无活跃会话（可用 CLI connect 建立）";
      $("ov-target-part").textContent = "—";
      $("ov-target-meta").textContent = "Flash / RAM —";
      renderTracePills(null);
    }

    rebuildGlobalSessionSelect();

    var tbody = $("overview-sessions-body");
    clearChildren(tbody);
    if (state.sessions.length === 0) {
      var trEmpty = el("tr");
      var tdEmpty = el("td", "hint", "当前无活跃会话");
      tdEmpty.colSpan = 7;
      trEmpty.appendChild(tdEmpty);
      tbody.appendChild(trEmpty);
    }
    var leases = ov.leases || ov.active_leases || [];
    state.sessions.forEach(function (s) {
      var tr = el("tr", "clickable" + (s.session_id === state.globalSessionId ? " selected-row" : ""));
      tr.appendChild(el("td", "mono", s.session_id));
      tr.appendChild(el("td", null, s.backend || "—"));
      tr.appendChild(el("td", "mono", s.probe_serial || "—"));
      var tdState = el("td");
      var runState = s.run_state || "—";
      tdState.appendChild(el("span", "badge " + (runState === "running" ? "state-running" : "state-halted"), runState));
      tr.appendChild(tdState);
      tr.appendChild(el("td", "mono", s.stop_id !== undefined ? s.stop_id : "—"));
      var lease = s.lease;
      if (!lease) {
        for (var k = 0; k < leases.length; k++) {
          if (leases[k].session_id === s.session_id) {
            lease = leases[k];
            break;
          }
        }
      }
      var leaseTxt = lease
        ? lease.lease_id + " (剩余 " + fmtMs(lease.expires_at_ms - Date.now()) + ")"
        : "未持有 / —";
      tr.appendChild(el("td", "mono", leaseTxt));
      tr.appendChild(el("td", null, (s.elf_configured || s.elf_path ? "ELF✓" : "ELF—") + " / " + (s.svd_configured || s.svd_path ? "SVD✓" : "SVD—")));
      tr.addEventListener("click", function () {
        setGlobalSession(s.session_id);
      });
      tbody.appendChild(tr);
    });

    var tasksBox = $("overview-tasks");
    clearChildren(tasksBox);
    var tasks = ov.tasks || ov.active_tasks || [];
    if (tasks.length === 0) {
      tasksBox.appendChild(el("span", "hint", "暂无运行中的后台任务"));
    }
    tasks.forEach(function (t) {
      var txt = (t.task_id || "") + " [" + (t.kind || "") + "] " + (t.state || "") +
        " samples=" + (t.samples || 0) + " bytes=" + (t.bytes_collected || 0);
      tasksBox.appendChild(el("span", "task-chip", txt));
    });
  }

  function renderTracePills(trace) {
    var box = $("ov-trace-pills");
    clearChildren(box);
    var names = ["swo_itm", "rtt_hostside", "etm_stream", "etb_mtb"];
    names.forEach(function (key) {
      var on = !!(trace && trace[key]);
      box.appendChild(el("span", "pill " + (on ? "on" : "off"), key + ": " + (on ? "true" : "false")));
    });
  }

  function rebuildGlobalSessionSelect() {
    var sel = $("global-session-select");
    clearChildren(sel);
    sel.appendChild(el("option", null, "（自动/单一会话）")).value = "";
    sel.options[0].value = "";
    state.sessions.forEach(function (s) {
      var opt = el("option", null, s.session_id + " (" + (s.backend || "") + ", " + (s.probe_serial || "—") + ", " + (s.run_state || "—") + ")");
      opt.value = s.session_id;
      sel.appendChild(opt);
    });
    sel.value = state.globalSessionId;
  }

  function setGlobalSession(sid) {
    state.globalSessionId = sid || "";
    $("global-session-select").value = state.globalSessionId;
    renderOverview();
  }

  /* ---------------- Actions ---------------- */
  function postAction(action, params, sessionId, useDefaultSession) {
    var body = {
      action: action,
      params: params || {}
    };
    var sid = sessionId !== undefined ? sessionId : state.globalSessionId;
    if (sid) {
      body.session_id = sid;
    } else if (useDefaultSession === false) {
      delete body.session_id;
    }
    return apiFetch("/api/action", {
      method: "POST",
      headers: headersJson(),
      body: JSON.stringify(body)
    }).then(function (res) {
      if (res && res.ok === false) {
        var e = new Error(res.error && res.error.message ? res.error.code + ": " + res.error.message : "动作失败");
        e.body = res;
        throw e;
      }
      return res && res.result !== undefined ? res.result : res;
    });
  }

  /* ---------------- Curves (Canvas) ---------------- */
  function formatSampleTaskLabel(taskId) {
    var sum = null;
    for (var i = 0; i < state.sampleSummaries.length; i++) {
      if (state.sampleSummaries[i].task_id === taskId) {
        sum = state.sampleSummaries[i];
        break;
      }
    }
    if (sum) {
      return taskId + " (" + (sum.duration_ms || 0) + "ms, " + (sum.samples || 0) + " 样本)";
    }
    var meta = state.sampleTaskMeta[taskId];
    if (meta) {
      return taskId + (meta.running ? " (进行中, " + meta.samples + " 行)" : "");
    }
    return taskId;
  }

  function ensureOptionExists(sel, value, label) {
    for (var i = 0; i < sel.options.length; i++) {
      if (sel.options[i].value === value) {
        sel.options[i].textContent = label;
        return;
      }
    }
    var opt = el("option", null, label);
    opt.value = value;
    sel.appendChild(opt);
  }

  function rebuildSampleTaskSelect() {
    var sel = $("sample-task-select");
    clearChildren(sel);
    var placeholder = el("option", null, "（选择任务或开始新采样）");
    placeholder.value = "";
    sel.appendChild(placeholder);
    var known = {};
    for (var i = state.sampleSummaries.length - 1; i >= 0; i--) {
      var item = state.sampleSummaries[i];
      if (item && item.task_id) {
        known[item.task_id] = true;
        ensureOptionExists(sel, item.task_id, formatSampleTaskLabel(item.task_id));
      }
    }
    Object.keys(state.sampleTaskMeta).forEach(function (tid) {
      if (!known[tid]) {
        ensureOptionExists(sel, tid, formatSampleTaskLabel(tid));
      }
    });
    sel.value = state.activeSampleTaskId || "";
  }

  function loadSampleSummaries(reselectCurrent) {
    return apiFetch("/api/samples").then(function (res) {
      state.sampleSummaries = res.samples || [];
      rebuildSampleTaskSelect();
      if (reselectCurrent && state.activeSampleTaskId) {
        $("sample-task-select").value = state.activeSampleTaskId;
      }
    }).catch(function (err) {
      showToast("加载采样任务失败：" + err.message, true);
    });
  }

  function selectSampleTask(taskId) {
    state.activeSampleTaskId = taskId || "";
    state.zoom = null;
    rebuildSampleTaskSelect();
    if (!taskId) {
      state.sampleRows = [];
      state.sampleColumns = [];
      drawChart();
      renderLegend();
      return;
    }
    $("sample-status-line").textContent = "正在从服务端加载采样数据 " + taskId + " …";
    apiFetch("/api/samples/" + encodeURIComponent(taskId) + "/data?max_points=2000")
      .then(function (res) {
        if (state.activeSampleTaskId !== taskId) {
          return;
        }
        state.sampleColumns = (res.columns || []).slice();
        state.sampleRows = (res.rows || []).slice();
        if (state.sampleColumns.length > 0 && state.sampleColumns[0] === "seq") {
          // rows are [seq, t_ms, v1, ...]; columns metadata excludes or includes seq handled in col accessor
        }
        state.hiddenSeries = {};
        $("sample-status-line").textContent =
          "任务 " + taskId + " | 原始行数 " + (res.original_rows || state.sampleRows.length) +
          " | 显示 " + (res.returned_rows || state.sampleRows.length) + " 行" +
          (res.downsampled ? "（已 min/max 保峰降采样）" : "");
        drawChart();
        renderLegend();
      })
      .catch(function (err) {
        showToast("读取采样数据失败：" + err.message, true);
        $("sample-status-line").textContent = "读取采样数据失败：" + err.message;
      });
  }

  // Rows format: [seq, t_ms, val0, val1, ...]; value columns map to colIdx starting at 0 -> row[colIdx + 2]
  function colValueCount() {
    return Math.max(state.sampleColumns.length, state.sampleRows.length > 0 ? state.sampleRows[0].length - 2 : 0);
  }

  function columnName(idx) {
    return state.sampleColumns[idx] || ("col" + idx);
  }

  function resizeCanvas() {
    var canvas = $("sample-canvas");
    var container = $("chart-container");
    if (!canvas || !container) {
      return;
    }
    var dpr = window.devicePixelRatio || 1;
    var w = Math.max(300, container.clientWidth);
    var h = Math.max(200, container.clientHeight);
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
  }

  function seriesBounds(rows) {
    var nCols = colValueCount();
    var mins = new Array(nCols).fill(Infinity);
    var maxs = new Array(nCols).fill(-Infinity);
    for (var i = 0; i < rows.length; i++) {
      var r = rows[i];
      for (var c = 0; c < nCols; c++) {
        var v = r[c + 2];
        if (typeof v === "number" && isFinite(v)) {
          if (v < mins[c]) { mins[c] = v; }
          if (v > maxs[c]) { maxs[c] = v; }
        }
      }
    }
    return { mins: mins, maxs: maxs };
  }

  function drawChart() {
    var canvas = $("sample-canvas");
    if (!canvas || state.activeTab !== "curves") {
      return;
    }
    var container = $("chart-container");
    var dpr = window.devicePixelRatio || 1;
    var w = container.clientWidth;
    var h = container.clientHeight;
    if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
      resizeCanvas();
    }
    var ctx = canvas.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);
    ctx.fillStyle = "#0a0d12";
    ctx.fillRect(0, 0, w, h);

    var padL = 68, padR = 24, padT = 22, padB = 34;
    var plotW = Math.max(10, w - padL - padR);
    var plotH = Math.max(10, h - padT - padB);

    // Grid
    ctx.strokeStyle = "#1e2632";
    ctx.lineWidth = 1;
    ctx.font = "11px " + "monospace";
    ctx.fillStyle = "#6e7681";
    for (var g = 0; g <= 5; g++) {
      var y = padT + (plotH * g) / 5;
      ctx.beginPath();
      ctx.moveTo(padL, y);
      ctx.lineTo(padL + plotW, y);
      ctx.stroke();
    }
    for (var gx = 0; gx <= 8; gx++) {
      var x = padL + (plotW * gx) / 8;
      ctx.beginPath();
      ctx.moveTo(x, padT);
      ctx.lineTo(x, padT + plotH);
      ctx.stroke();
    }

    var rows = state.sampleRows;
    if (!rows || rows.length === 0) {
      ctx.fillStyle = "#8b949e";
      ctx.font = "14px sans-serif";
      ctx.textAlign = "center";
      ctx.fillText("暂无采样数据，请选择任务或点击开始采样", padL + plotW / 2, padT + plotH / 2);
      $("chart-range-label").textContent = "时间窗：—";
      return;
    }

    var dataMinT = Number(rows[0][1]) || 0;
    var dataMaxT = Number(rows[rows.length - 1][1]) || dataMinT + 1;
    if (dataMaxT <= dataMinT) {
      dataMaxT = dataMinT + 1;
    }
    var xMin = state.zoom ? state.zoom[0] : dataMinT;
    var xMax = state.zoom ? state.zoom[1] : dataMaxT;
    if (xMax - xMin < 1) {
      xMax = xMin + 1;
    }

    var visible = rows.filter(function (r) {
      return Number(r[1]) >= xMin && Number(r[1]) <= xMax;
    });
    var boundsSource = visible.length >= 2 ? visible : rows;
    var b = seriesBounds(boundsSource);
    var nCols = colValueCount();
    var yMin = Infinity, yMax = -Infinity;
    for (var c = 0; c < nCols; c++) {
      if (state.hiddenSeries[c]) {
        continue;
      }
      if (b.mins[c] < yMin) { yMin = b.mins[c]; }
      if (b.maxs[c] > yMax) { yMax = b.maxs[c]; }
    }
    if (!isFinite(yMin) || !isFinite(yMax)) {
      yMin = -1;
      yMax = 1;
    }
    if (yMax - yMin < 1e-9) {
      yMin -= 1;
      yMax += 1;
    } else {
      var padY = (yMax - yMin) * 0.08;
      yMin -= padY;
      yMax += padY;
    }

    ctx.fillStyle = "#8b949e";
    ctx.textAlign = "right";
    for (var ty = 0; ty <= 5; ty++) {
      var vy = yMax - ((yMax - yMin) * ty) / 5;
      var py = padT + (plotH * ty) / 5;
      ctx.fillText(Number(vy.toFixed(3)).toString(), padL - 8, py + 4);
    }
    ctx.textAlign = "center";
    for (var tx = 0; tx <= 8; tx++) {
      var vt = xMin + ((xMax - xMin) * tx) / 8;
      var px = padL + (plotW * tx) / 8;
      ctx.fillText(vt.toFixed(0) + "ms", px, padT + plotH + 20);
    }
    $("chart-range-label").textContent = "时间窗：" + xMin.toFixed(0) + " ms → " + xMax.toFixed(0) + " ms（全量 " + dataMinT + "–" + dataMaxT + " ms）";

    function sx(t) { return padL + ((t - xMin) / (xMax - xMin)) * plotW; }
    function sy(v) { return padT + plotH - ((v - yMin) / (yMax - yMin)) * plotH; }

    for (var ci = 0; ci < nCols; ci++) {
      if (state.hiddenSeries[ci]) {
        continue;
      }
      ctx.strokeStyle = COLORS[ci % COLORS.length];
      ctx.lineWidth = 1.6;
      ctx.beginPath();
      var started = false;
      for (var ri = 0; ri < rows.length; ri++) {
        var r = rows[ri];
        var t = Number(r[1]);
        if (t < xMin || t > xMax) {
          continue;
        }
        var val = r[ci + 2];
        if (typeof val !== "number" || !isFinite(val)) {
          started = false;
          continue;
        }
        var px2 = sx(t);
        var py2 = sy(val);
        if (!started) {
          ctx.moveTo(px2, py2);
          started = true;
        } else {
          ctx.lineTo(px2, py2);
        }
      }
      ctx.stroke();
    }

    // Drag selection overlay
    if (state.dragStartX !== null && state.dragCurrentX !== null) {
      var x1 = Math.max(padL, Math.min(padL + plotW, Math.min(state.dragStartX, state.dragCurrentX)));
      var x2 = Math.max(padL, Math.min(padL + plotW, Math.max(state.dragStartX, state.dragCurrentX)));
      ctx.fillStyle = "rgba(88, 166, 255, 0.2)";
      ctx.fillRect(x1, padT, x2 - x1, plotH);
      ctx.strokeStyle = "#58a6ff";
      ctx.strokeRect(x1, padT, x2 - x1, plotH);
    }

    // Hover crosshair
    if (state.hoverX !== null && state.dragStartX === null) {
      var hx = state.hoverX;
      if (hx >= padL && hx <= padL + plotW) {
        ctx.strokeStyle = "rgba(230, 237, 243, 0.5)";
        ctx.setLineDash([4, 4]);
        ctx.beginPath();
        ctx.moveTo(hx, padT);
        ctx.lineTo(hx, padT + plotH);
        ctx.stroke();
        ctx.setLineDash([]);
        renderHoverTooltip((hx - padL) / plotW * (xMax - xMin) + xMin, hx, padT, padL + plotW);
      } else {
        $("chart-tooltip").className = "chart-tooltip hidden";
      }
    } else if (state.hoverX === null) {
      $("chart-tooltip").className = "chart-tooltip hidden";
    }
    state._plotGeom = { padL: padL, padT: padT, plotW: plotW, plotH: plotH };
  }

  function renderHoverTooltip(targetT, screenX, topY, rightLimit) {
    var rows = state.sampleRows;
    if (!rows || rows.length === 0) {
      return;
    }
    // Binary search nearest row by t_ms
    var lo = 0, hi = rows.length - 1;
    while (lo < hi) {
      var mid = (lo + hi) >> 1;
      if (Number(rows[mid][1]) < targetT) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }
    var idx = lo;
    if (idx > 0 && Math.abs(Number(rows[idx - 1][1]) - targetT) <= Math.abs(Number(rows[idx][1]) - targetT)) {
      idx = idx - 1;
    }
    var row = rows[idx];
    var tip = $("chart-tooltip");
    clearChildren(tip);
    tip.appendChild(el("div", null, "最近点 t_ms=" + row[1] + " (seq=" + row[0] + ")"));
    var nCols = colValueCount();
    for (var c = 0; c < nCols; c++) {
      if (state.hiddenSeries[c]) {
        continue;
      }
      var tr = el("div", "tooltip-row");
      var label = el("span", null, columnName(c));
      label.style.color = COLORS[c % COLORS.length];
      var v = row[c + 2];
      tr.appendChild(label);
      tr.appendChild(el("span", null, v === null || v === undefined ? "ERR" : String(Number(v.toFixed(5)))));
      tip.appendChild(tr);
    }
    tip.className = "chart-tooltip";
    var leftPx = screenX + 16;
    if (leftPx + 210 > rightLimit) {
      leftPx = Math.max(4, screenX - 225);
    }
    tip.style.left = leftPx + "px";
    tip.style.top = (topY + 10) + "px";
  }

  function renderLegend() {
    var box = $("sample-legend");
    clearChildren(box);
    var nCols = colValueCount();
    var allBounds = seriesBounds(state.sampleRows);
    for (var c = 0; c < nCols; c++) {
      (function (colIdx) {
        var chip = el("div", "legend-chip" + (state.hiddenSeries[colIdx] ? " disabled" : ""));
        var sw = el("span", "legend-swatch");
        sw.style.background = COLORS[colIdx % COLORS.length];
        chip.appendChild(sw);
        var mn = isFinite(allBounds.mins[colIdx]) ? Number(allBounds.mins[colIdx].toFixed(3)) : "—";
        var mx = isFinite(allBounds.maxs[colIdx]) ? Number(allBounds.maxs[colIdx].toFixed(3)) : "—";
        var lastVal = "—";
        for (var i = state.sampleRows.length - 1; i >= 0; i--) {
          if (typeof state.sampleRows[i][colIdx + 2] === "number") {
            lastVal = Number(state.sampleRows[i][colIdx + 2].toFixed(3));
            break;
          }
        }
        chip.appendChild(el("span", null, columnName(colIdx) + " [min=" + mn + " max=" + mx + " last=" + lastVal + "]"));
        chip.addEventListener("click", function () {
          state.hiddenSeries[colIdx] = !state.hiddenSeries[colIdx];
          renderLegend();
          drawChart();
        });
        box.appendChild(chip);
      })(c);
    }
  }

  /* ---------------- Logs ---------------- */
  function currentLogRegex() {
    var pat = $("log-regex-input").value;
    var errBox = $("log-regex-error");
    if (!pat) {
      errBox.className = "inline-error hidden";
      return null;
    }
    try {
      var re = new RegExp(pat);
      errBox.className = "inline-error hidden";
      return re;
    } catch (e) {
      errBox.textContent = "非法正则表达式：" + e.message + "（暂不应用过滤）";
      errBox.className = "inline-error";
      return null;
    }
  }

  function appendLogEvent(msg) {
    var text;
    var src = msg.source || "rtt";
    if (src === "serial") {
      text = "port=" + (msg.port || "") + " bytes_read=" + (msg.bytes_read || 0) +
        " matched=" + (msg.matched ? "true" : "false") +
        " stop_reason=" + (msg.stop_reason || "") +
        (msg.head_preview ? " | head: " + msg.head_preview : "");
    } else {
      text = msg.text || "";
    }
    var warnings = Array.isArray(msg.warnings) ? msg.warnings : [];
    if (msg.overflow_suspected || warnings.length > 0) {
      showLogWarning((msg.overflow_suspected ? "检测到 RTT 溢出风险 (overflow_suspected=true) " : "") +
        warnings.join("；"));
    }
    if (!text) {
      return;
    }
    // Split lines while keeping useful non-empty lines
    var parts = String(text).split(/\r?\n/);
    for (var i = 0; i < parts.length; i++) {
      if (parts[i].length === 0) {
        continue;
      }
      state.logLines.push({ ts: Date.now(), src: src, text: parts[i] });
    }
    var trimmed = false;
    if (state.logLines.length > 5000) {
      var excess = state.logLines.length - 5000;
      state.logLines.splice(0, excess);
      state.logDroppedCount += excess;
      trimmed = true;
    }
    if (state.activeTab === "logs") {
      if (trimmed) {
        $("log-trim-notice").textContent = "已裁剪旧日志行，仅保留最近 5000 行（累计裁剪 " + state.logDroppedCount + " 行）";
        $("log-trim-notice").className = "trim-notice";
      }
      renderLogs();
    }
  }

  function showLogWarning(text) {
    if (!text) {
      return;
    }
    $("log-warn-text").textContent = "[" + fmtClock(Date.now()).slice(0, 8) + "] " + text;
    $("log-warn-banner").className = "warn-banner";
  }

  function renderLogs() {
    var re = currentLogRegex();
    var onlyMatch = $("log-only-match").checked;
    var box = $("log-output");
    clearChildren(box);
    var matched = 0;
    for (var i = 0; i < state.logLines.length; i++) {
      var item = state.logLines[i];
      var isMatch = re ? re.test(item.text) : false;
      if (isMatch) {
        matched++;
      }
      if (onlyMatch && re && !isMatch) {
        continue;
      }
      var line = el("div", "log-line");
      line.appendChild(el("span", "log-ts", fmtClock(item.ts)));
      line.appendChild(el("span", "log-src " + (item.src === "serial" ? "serial" : "rtt"), item.src === "serial" ? "UART" : "RTT"));
      var spanText = el("span", null, item.text);
      if (isMatch) {
        spanText.style.color = "#f2cc60";
      }
      line.appendChild(spanText);
      box.appendChild(line);
    }
    $("log-match-count").textContent = "匹配 " + matched;
    if ($("log-autoscroll").checked) {
      box.scrollTop = box.scrollHeight;
    }
  }

  /* ---------------- Fault Diagnosis ---------------- */
  function loadDiagnoses() {
    return apiFetch("/api/diagnoses").then(function (res) {
      state.diagnoses = res.diagnoses || res.items || [];
      rebuildDiagnosisSelect();
    }).catch(function (err) {
      showToast("加载诊断列表失败：" + err.message, true);
    });
  }

  function rebuildDiagnosisSelect() {
    var sel = $("diagnosis-select");
    clearChildren(sel);
    var ph = el("option", null, state.diagnoses.length ? "（选择历史诊断报告）" : "（暂无诊断报告）");
    ph.value = "";
    sel.appendChild(ph);
    for (var i = state.diagnoses.length - 1; i >= 0; i--) {
      var d = state.diagnoses[i];
      var loc = d.pc_location ? " | " + d.pc_location : "";
      var label = fmtClock(d.created_ms).slice(0, 8) + " | " + (d.session_id || "") +
        " | active_fault=" + (d.active_fault ? "true" : "false") + " | stop#" + (d.stop_id || 0) + loc;
      var opt = el("option", null, label);
      opt.value = d.id;
      sel.appendChild(opt);
    }
    sel.value = state.selectedDiagnosisId || "";
  }

  function selectDiagnosis(id) {
    if (!id) {
      return;
    }
    state.selectedDiagnosisId = id;
    $("diagnosis-select").value = id;
    apiFetch("/api/diagnoses/" + encodeURIComponent(id)).then(function (rep) {
      var full = rep && rep.report ? rep.report : rep;
      state.currentDiagnosis = full;
      renderDiagnosis(full);
    }).catch(function (err) {
      showToast("读取诊断报告失败：" + err.message, true);
    });
  }

  function renderAddrResolution(box, title, addr, res) {
    box.appendChild(el("div", "mono", title + ": " + fmtHex(addr)));
    if (res) {
      if (res.function) {
        box.appendChild(el("div", "pc-highlight", res.function + (res.symbol_offset ? " +0x" + res.symbol_offset.toString(16) : "")));
      }
      if (res.location) {
        var loc = res.location;
        var bn = loc.basename || (loc.file || "").split(/[\\/]/).pop();
        box.appendChild(el("div", "pc-highlight", bn + ":" + loc.line));
        box.appendChild(el("div", "muted-path", loc.file || ""));
      } else if (!res.function) {
        box.appendChild(el("div", "muted-path", "无符号/源码行信息（未加载 ELF 或无 DWARF 行表）"));
      }
    }
  }

  function renderDiagnosis(rep) {
    var root = $("fault-content");
    clearChildren(root);
    if (!rep) {
      root.appendChild(el("div", "empty-state", "未选择诊断报告。"));
      return;
    }
    var diag = rep.diagnosis || {};
    var active = !!(rep.active_fault || rep.fault_detected || diag.active_fault);
    var stopId = rep.stop_id !== undefined ? rep.stop_id : 0;

    var banner = el("div", "fault-banner " + (active ? "fault-on" : "fault-off"));
    var bLeft = el("div");
    bLeft.appendChild(el("div", "fault-banner-title", active ? "检测到活动故障 (HardFault / Fault Active)" : "当前未检测到活动故障"));
    var ex = diag.exception || {};
    bLeft.appendChild(el("div", "fault-banner-meta",
      "异常: " + (ex.name || (active ? "Unknown" : "None")) +
      " (编号 #" + (ex.number !== undefined ? ex.number : "—") + ")" +
      " | stop_id = " + stopId +
      " | 会话 = " + (rep.session_id || "—")));
    banner.appendChild(bLeft);
    banner.appendChild(el("div", null, diag.summary || rep.note || ""));
    root.appendChild(banner);

    var grid = el("div", "fault-grid");
    var leftCol = el("div");
    var rightCol = el("div");
    grid.appendChild(leftCol);
    grid.appendChild(rightCol);

    // Left 1: fault register bit decoding
    var regBox = el("div", "panel-box fault-section");
    regBox.appendChild(el("h3", null, "故障寄存器逐位解码"));
    var raw = (diag.fault_registers && diag.fault_registers.raw) || rep.fault_registers || {};
    var scs = diag.scs_registers || {};
    var rawBar = el("div", "reg-raw-bar");
    [
      ["CFSR", raw.cfsr !== undefined ? raw.cfsr : scs.cfsr],
      ["HFSR", raw.hfsr !== undefined ? raw.hfsr : scs.hfsr],
      ["DFSR", raw.dfsr !== undefined ? raw.dfsr : scs.dfsr],
      ["MMFAR", raw.mmfar !== undefined ? raw.mmfar : scs.mmfar],
      ["BFAR", raw.bfar !== undefined ? raw.bfar : scs.bfar],
      ["AFSR", raw.afsr !== undefined ? raw.afsr : scs.afsr]
    ].forEach(function (pair) {
      rawBar.appendChild(el("span", "reg-raw-item", pair[0] + "=" + fmtHex(pair[1])));
    });
    regBox.appendChild(rawBar);

    var bitsWrap = el("div", "table-wrap");
    var bt = el("table");
    var bh = el("thead");
    var bhr = el("tr");
    ["寄存器", "Bit", "位名", "中文/描述"].forEach(function (h) { bhr.appendChild(el("th", null, h)); });
    bh.appendChild(bhr);
    bt.appendChild(bh);
    var bb = el("tbody");
    var bits = (diag.fault_registers && diag.fault_registers.decoded_bits) || [];
    if (bits.length === 0) {
      var tr0 = el("tr");
      var td0 = el("td", "hint", "无置位的故障位（CFSR/HFSR/DFSR 解码位为空）");
      td0.colSpan = 4;
      tr0.appendChild(td0);
      bb.appendChild(tr0);
    }
    bits.forEach(function (b) {
      var tr = el("tr");
      tr.appendChild(el("td", "mono", b.register));
      tr.appendChild(el("td", "mono", b.bit));
      tr.appendChild(el("td", "mono text-err", b.name));
      tr.appendChild(el("td", null, b.description));
      bb.appendChild(tr);
    });
    bt.appendChild(bb);
    bitsWrap.appendChild(bt);
    regBox.appendChild(bitsWrap);
    var vflags = (diag.fault_registers && diag.fault_registers.valid_flags) || [];
    if (vflags.length) {
      var vfUl = el("ul", "hyp-evidence");
      vflags.forEach(function (v) { vfUl.appendChild(el("li", null, v)); });
      regBox.appendChild(vfUl);
    }

    // SVD lookups
    var fl = diag.fault_location || {};
    ["bfar_svd", "mmfar_svd"].forEach(function (k) {
      var s = fl[k];
      if (s) {
        var sb = el("div", "svd-box", (k === "bfar_svd" ? "BFAR SVD 反解: " : "MMFAR SVD 反解: ") +
          s.peripheral + (s.register ? " -> " + s.register : "") +
          " (base=" + fmtHex(s.base_address) + ", offset=" + fmtHex(s.peripheral_offset) + ")");
        regBox.appendChild(sb);
      }
    });
    leftCol.appendChild(regBox);

    // Left 2: exception stack frame
    var frameBox = el("div", "panel-box fault-section");
    frameBox.appendChild(el("h3", null, "硬件异常栈帧"));
    var efi = diag.exception_frame || null;
    var frame = (efi && efi.frame) || rep.exception_frame || null;
    if (efi) {
      frameBox.appendChild(el("div", "card-sub",
        "MSP=" + fmtHex(efi.msp) + " | PSP=" + fmtHex(efi.psp) + " | 基址=" + fmtHex(efi.base_address) +
        " | frame_source=" + (efi.frame_source || "—") + " | 类型=" + (efi.frame_type || "—")));
      frameBox.appendChild(el("div", "card-sub",
        "SP 在合法 RAM 内: " + (efi.sp_in_ram ? "是 ✓" : "否 ✗") +
        " | 栈 8 字节对齐: " + (efi.sp_aligned ? "是 ✓" : "否 ✗")));
    }
    if (frame) {
      var ft = el("table");
      var fb = el("tbody");
      [["r0", frame.r0], ["r1", frame.r1], ["r2", frame.r2], ["r3", frame.r3],
       ["r12", frame.r12], ["lr", frame.lr], ["pc", frame.pc], ["xpsr", frame.xpsr]].forEach(function (kv) {
        var tr = el("tr");
        tr.appendChild(el("td", "mono", kv[0]));
        tr.appendChild(el("td", "mono", fmtHex(kv[1])));
        fb.appendChild(tr);
      });
      ft.appendChild(fb);
      var ftWrap = el("div", "table-wrap");
      ftWrap.appendChild(ft);
      frameBox.appendChild(ftWrap);
    } else {
      frameBox.appendChild(el("div", "hint", "未获取到异常栈帧（目标可能不在异常处理上下文或未提供栈信息）"));
    }
    leftCol.appendChild(frameBox);

    // Right 1: fault location & call stack
    var locBox = el("div", "panel-box fault-section");
    locBox.appendChild(el("h3", null, "故障位置与调用栈"));
    renderAddrResolution(locBox, "stacked PC", fl.stacked_pc, fl.pc_resolution);
    if (fl.caller_lr !== undefined && fl.caller_lr !== null) {
      locBox.appendChild(el("div", "mono", "caller LR: " + fmtHex(fl.caller_lr)));
      if (fl.caller_resolution) {
        var cr = fl.caller_resolution;
        locBox.appendChild(el("div", "card-sub",
          "调用者: " + (cr.function || "—") + (cr.location ? " (" + (cr.location.basename || cr.location.file) + ":" + cr.location.line + ")" : "")));
      }
    }
    var st = diag.stack_trace || { frames: [] };
    var stWrap = el("div", "table-wrap");
    var stTable = el("table");
    var sth = el("thead");
    var sthr = el("tr");
    ["#", "PC", "函数 / 位置", "method", "confidence"].forEach(function (h) { sthr.appendChild(el("th", null, h)); });
    sth.appendChild(sthr);
    stTable.appendChild(sth);
    var stb = el("tbody");
    (st.frames || []).forEach(function (f) {
      var tr = el("tr");
      tr.appendChild(el("td", "mono", f.index));
      tr.appendChild(el("td", "mono", fmtHex(f.pc)));
      var where = f.function || "—";
      if (f.location) {
        where += " (" + (f.location.basename || f.location.file) + ":" + f.location.line + ")";
      }
      tr.appendChild(el("td", null, where));
      tr.appendChild(el("td", "mono", f.method || "—"));
      tr.appendChild(el("td", null, f.confidence || "—"));
      stb.appendChild(tr);
    });
    stTable.appendChild(stb);
    stWrap.appendChild(stTable);
    locBox.appendChild(stWrap);
    rightCol.appendChild(locBox);

    // Right 2: hypotheses
    var hypWrapOuter = el("div", "panel-box fault-section");
    hypWrapOuter.appendChild(el("h3", null, "排序假设（最多 3 条）"));
    var hyps = diag.hypotheses || [];
    if (hyps.length === 0) {
      hypWrapOuter.appendChild(el("div", "hint", "当前没有生成故障假设（未检测到活动故障时属正常）。"));
    } else {
      var hypList = el("div", "hypothesis-list");
      hyps.slice(0, 3).forEach(function (h, idx) {
        var card = el("div", "hypothesis-card");
        var head = el("div", "hyp-header");
        var left = el("div");
        left.appendChild(el("span", "hyp-rank", h.rank || (idx + 1)));
        var conf = String(h.confidence || "medium").toLowerCase();
        var pillCls = conf === "high" ? "badge badge-ok" : (conf === "medium" ? "badge badge-warn" : "badge badge-neutral");
        left.appendChild(el("span", pillCls, "confidence: " + (h.confidence || "medium")));
        left.appendChild(el("span", "mono", "  " + (h.code || "")));
        head.appendChild(left);
        card.appendChild(head);
        card.appendChild(el("div", "hyp-summary", h.summary || ""));
        var evs = el("ul", "hyp-evidence");
        (h.supporting_evidence || []).forEach(function (e) {
          evs.appendChild(el("li", null, e));
        });
        card.appendChild(evs);
        if (h.next_action && h.next_action.command) {
          var cmdBox = el("div", "cmd-box");
          cmdBox.appendChild(el("code", null, h.next_action.command));
          var copyBtn = el("button", "btn btn-sm btn-secondary", "复制命令");
          copyBtn.type = "button";
          copyBtn.addEventListener("click", function () {
            var cmdText = h.next_action.command;
            function done() {
              copyBtn.textContent = "已复制";
              setTimeout(function () { copyBtn.textContent = "复制命令"; }, 1600);
            }
            function fallback() {
              var ta = document.createElement("textarea");
              ta.value = cmdText;
              document.body.appendChild(ta);
              ta.select();
              try { document.execCommand("copy"); done(); } catch (e) { showToast("请手动复制：" + cmdText, true); }
              document.body.removeChild(ta);
            }
            if (navigator.clipboard && navigator.clipboard.writeText) {
              navigator.clipboard.writeText(cmdText).then(done).catch(fallback);
            } else {
              fallback();
            }
          });
          cmdBox.appendChild(copyBtn);
          card.appendChild(cmdBox);
          if (h.next_action.reason) {
            card.appendChild(el("div", "hint", "理由：" + h.next_action.reason));
          }
        }
        hypList.appendChild(card);
      });
      hypWrapOuter.appendChild(hypList);
    }
    rightCol.appendChild(hypWrapOuter);

    root.appendChild(grid);

    var details = el("details", "panel-box raw-json-box");
    var summary = el("summary", null, "完整原始 JSON 报告（点击展开核对）");
    details.appendChild(summary);
    var pre = el("pre", "json-view", JSON.stringify(rep, null, 2));
    details.appendChild(pre);
    root.appendChild(details);
  }

  function downloadDiagnosis() {
    var id = state.selectedDiagnosisId;
    if (!id) {
      showToast("请先选择一份诊断报告", true);
      return;
    }
    apiFetch("/api/diagnoses/" + encodeURIComponent(id)).then(function (rep) {
      var data = rep && rep.report ? rep.report : rep;
      var blob = new Blob([JSON.stringify(data, null, 2)], { type: "application/json;charset=utf-8" });
      var url = URL.createObjectURL(blob);
      var a = document.createElement("a");
      a.href = url;
      a.download = "embedpilot-diagnosis-" + id + ".json";
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      setTimeout(function () { URL.revokeObjectURL(url); }, 5000);
    }).catch(function (err) {
      showToast("下载证据失败：" + err.message, true);
    });
  }

  /* ---------------- Audit ---------------- */
  function loadAudit() {
    return apiFetch("/api/audit?limit=100").then(function (res) {
      state.auditEntries = res.entries || [];
      if (state.activeTab === "audit") {
        renderAuditTable();
      }
    }).catch(function (err) {
      showToast("加载审计日志失败：" + err.message, true);
    });
  }

  function updateAuditPausedBadge() {
    var badge = $("audit-paused-badge");
    if (state.auditPaused) {
      badge.textContent = "有 " + state.auditPending.length + " 条新记录";
      badge.className = "badge badge-warn";
    } else {
      badge.className = "badge badge-warn hidden";
    }
  }

  function isAuditRejected(e) {
    if (typeof e.exit_code === "number" && e.exit_code !== 0) {
      return true;
    }
    return e.outcome && e.outcome !== "ok";
  }

  function renderAuditTable() {
    var fSession = $("audit-filter-session").value.trim();
    var fLevel = $("audit-filter-level").value;
    var fErrors = $("audit-filter-errors").checked;
    var tbody = $("audit-tbody");
    clearChildren(tbody);
    var count = 0;
    for (var i = 0; i < state.auditEntries.length && count < 1000; i++) {
      var e = state.auditEntries[i];
      if (fSession && String(e.session_id || "").indexOf(fSession) < 0) {
        continue;
      }
      if (fLevel && String(e.safety_level || "") !== fLevel) {
        continue;
      }
      if (fErrors && !isAuditRejected(e)) {
        continue;
      }
      count++;
      var tr = el("tr");
      tr.appendChild(el("td", "mono", fmtClock(e.ts_ms || (e.ts ? Date.parse(e.ts) : Date.now()))));
      tr.appendChild(el("td", "mono", e.session_id || "—"));
      tr.appendChild(el("td", "mono", e.method || "—"));
      var tdLvl = el("td");
      var lvl = e.safety_level || "L0";
      tdLvl.appendChild(el("span", "badge lvl-" + lvl, lvl));
      tr.appendChild(tdLvl);
      var flags = [];
      if (e.confirmed) { flags.push("--confirm"); }
      if (e.confirm_flash) { flags.push("--confirm-flash"); }
      if (e.confirm_chip_erase) { flags.push("--confirm-chip-erase"); }
      tr.appendChild(el("td", "mono", flags.length ? flags.join(" ") : "—"));
      var tdOut = el("td");
      var ok = !isAuditRejected(e);
      tdOut.appendChild(el("span", "mono " + (ok ? "text-ok" : "text-err"), (e.outcome || "—") + " (exit=" + (e.exit_code !== undefined ? e.exit_code : "—") + ")"));
      tr.appendChild(tdOut);
      tr.appendChild(el("td", "mono", e.duration_ms !== undefined ? e.duration_ms : "—"));
      tbody.appendChild(tr);
    }
  }

  /* ---------------- Wiring ---------------- */
  function init() {
    var tabs = document.querySelectorAll(".tab-btn");
    for (var i = 0; i < tabs.length; i++) {
      tabs[i].addEventListener("click", function (ev) {
        switchTab(ev.currentTarget.getAttribute("data-tab"));
      });
    }

    $("token-form").addEventListener("submit", function (ev) {
      ev.preventDefault();
      var val = $("token-input").value.trim();
      if (!val) {
        return;
      }
      token = val;
      try { window.sessionStorage.setItem(sessionTokenStorageKey, token); } catch (e) { /* ignore */ }
      $("token-input").value = "";
      hideTokenBanner();
      connectWs();
      loadOverview();
    });

    $("global-session-select").addEventListener("change", function (ev) {
      setGlobalSession(ev.target.value);
    });

    $("btn-refresh-doctor").addEventListener("click", function () {
      switchTab("overview");
      runDoctor();
    });
    $("btn-reload-overview").addEventListener("click", function () { loadOverview(); });
    $("btn-run-doctor").addEventListener("click", function () { runDoctor(); });

    // Curves controls
    $("sample-task-select").addEventListener("change", function (ev) {
      selectSampleTask(ev.target.value);
    });
    $("btn-reload-samples").addEventListener("click", function () { loadSampleSummaries(true); });
    $("sample-start-form").addEventListener("submit", function (ev) {
      ev.preventDefault();
      var symbols = $("sample-symbols-input").value.split(",").map(function (s) { return s.trim(); }).filter(Boolean);
      if (symbols.length === 0) {
        showToast("请至少输入一个采样变量符号", true);
        return;
      }
      var params = {
        symbols: symbols,
        duration: Number($("sample-duration-input").value) || 5,
        period_ms: Number($("sample-period-input").value) || 50
      };
      var elfVal = $("sample-elf-input").value.trim();
      if (elfVal) {
        params.elf = elfVal;
      }
      $("sample-status-line").textContent = "正在启动采样任务…";
      postAction("sample_start", params).then(function (res) {
        var tid = res.task_id || (res.result && res.result.task_id) || "";
        if (tid) {
          state.activeSampleTaskId = tid;
          state.liveSampleTaskId = tid;
          state.sampleTaskMeta[tid] = { running: true, samples: 0 };
          state.sampleRows = [];
          state.zoom = null;
          $("sample-status-line").textContent = "采样进行中… task_id=" + tid + "（等待实时曲线批次）";
          rebuildSampleTaskSelect();
          $("sample-task-select").value = tid;
          drawChart();
          renderLegend();
        }
        showToast("采样已在 daemon 后台启动（task_id=" + (tid || "—") + "）");
      }).catch(function (err) {
        $("sample-status-line").textContent = "启动采样失败：" + err.message;
        showToast("启动采样失败：" + err.message, true);
      });
    });
    $("btn-sample-stop").addEventListener("click", function () {
      postAction("sample_stop", {}).then(function (res) {
        showToast("已请求停止采样（停止 " + (res.stopped_count !== undefined ? res.stopped_count : 0) + " 个任务）");
      }).catch(function (err) {
        showToast("停止采样失败：" + err.message, true);
      });
    });
    $("btn-reset-zoom").addEventListener("click", function () {
      state.zoom = null;
      drawChart();
    });

    var canvas = $("sample-canvas");
    canvas.addEventListener("mousedown", function (ev) {
      var rect = canvas.getBoundingClientRect();
      state.dragStartX = ev.clientX - rect.left;
      state.dragCurrentX = state.dragStartX;
    });
    window.addEventListener("mousemove", function (ev) {
      var rect = canvas.getBoundingClientRect();
      var x = ev.clientX - rect.left;
      if (state.dragStartX !== null) {
        state.dragCurrentX = x;
        drawChart();
      } else {
        var inCanvas = x >= 0 && x <= rect.width && (ev.clientY - rect.top) >= 0 && (ev.clientY - rect.top) <= rect.height;
        if (inCanvas && state.activeTab === "curves") {
          state.hoverX = x;
          drawChart();
        } else if (state.hoverX !== null) {
          state.hoverX = null;
          drawChart();
        }
      }
    });
    window.addEventListener("mouseup", function () {
      if (state.dragStartX === null) {
        return;
      }
      var geom = state._plotGeom || { padL: 68, plotW: canvas.clientWidth - 92 };
      var x1 = Math.max(geom.padL, Math.min(geom.padL + geom.plotW, Math.min(state.dragStartX, state.dragCurrentX)));
      var x2 = Math.max(geom.padL, Math.min(geom.padL + geom.plotW, Math.max(state.dragStartX, state.dragCurrentX)));
      state.dragStartX = null;
      state.dragCurrentX = null;
      if (x2 - x1 > 12 && state.sampleRows.length > 1) {
        var dataMinT = Number(state.sampleRows[0][1]);
        var dataMaxT = Number(state.sampleRows[state.sampleRows.length - 1][1]);
        var curMin = state.zoom ? state.zoom[0] : dataMinT;
        var curMax = state.zoom ? state.zoom[1] : dataMaxT;
        var newMin = curMin + ((x1 - geom.padL) / geom.plotW) * (curMax - curMin);
        var newMax = curMin + ((x2 - geom.padL) / geom.plotW) * (curMax - curMin);
        state.zoom = [newMin, Math.max(newMin + 1, newMax)];
      }
      drawChart();
    });
    canvas.addEventListener("wheel", function (ev) {
      ev.preventDefault();
      if (!state.sampleRows.length) {
        return;
      }
      var rect = canvas.getBoundingClientRect();
      var geom = state._plotGeom || { padL: 68, plotW: canvas.clientWidth - 92 };
      var mx = ev.clientX - rect.left;
      var ratio = Math.max(0, Math.min(1, (mx - geom.padL) / geom.plotW));
      var dataMinT = Number(state.sampleRows[0][1]);
      var dataMaxT = Number(state.sampleRows[state.sampleRows.length - 1][1]);
      var curMin = state.zoom ? state.zoom[0] : dataMinT;
      var curMax = state.zoom ? state.zoom[1] : dataMaxT;
      var center = curMin + (curMax - curMin) * ratio;
      var factor = ev.deltaY < 0 ? 0.8 : 1.25;
      var newSpan = Math.max(2, (curMax - curMin) * factor);
      state.zoom = [Math.max(dataMinT, center - newSpan * ratio), Math.min(dataMaxT, center + newSpan * (1 - ratio))];
      drawChart();
    }, { passive: false });
    canvas.addEventListener("mouseleave", function () {
      if (state.dragStartX === null) {
        state.hoverX = null;
        $("chart-tooltip").className = "chart-tooltip hidden";
      }
    });
    window.addEventListener("resize", function () {
      resizeCanvas();
      drawChart();
    });

    // Logs controls
    $("log-regex-input").addEventListener("input", function () { renderLogs(); });
    $("log-only-match").addEventListener("change", function () { renderLogs(); });
    $("btn-log-clear").addEventListener("click", function () {
      state.logLines = [];
      state.logDroppedCount = 0;
      $("log-trim-notice").className = "trim-notice hidden";
      renderLogs();
    });
    $("btn-log-warn-close").addEventListener("click", function () {
      $("log-warn-banner").className = "warn-banner hidden";
    });
    $("btn-rtt-start").addEventListener("click", function () {
      var ch = Number($("log-channel-input").value) || 0;
      postAction("rtt_stream_start", { channel: ch, duration: 60, interval_ms: 100 }).then(function (res) {
        showToast("已启动 RTT 监听任务 " + (res.task_id || "") + "（60s）");
      }).catch(function (err) {
        showLogWarning("启动 RTT 监听失败：" + err.message);
        showToast("启动 RTT 监听失败：" + err.message, true);
      });
    });
    $("btn-rtt-stop").addEventListener("click", function () {
      postAction("rtt_stop", {}).then(function (res) {
        showToast("已停止 " + (res.stopped_count || 0) + " 个 RTT 监听任务");
      }).catch(function (err) {
        showToast("停止 RTT 监听失败：" + err.message, true);
      });
    });

    // Fault controls
    $("diagnosis-select").addEventListener("change", function (ev) {
      if (ev.target.value) {
        state.diagnosesAutoFollow = false;
        selectDiagnosis(ev.target.value);
      }
    });
    $("btn-diagnose-run").addEventListener("click", function () {
      $("diagnose-status").textContent = "正在抓取故障现场 diagnose…";
      $("btn-diagnose-run").disabled = true;
      postAction("diagnose", {}).then(function (res) {
        $("btn-diagnose-run").disabled = false;
        var id = res && res.evidence && res.evidence.evidence_id ? res.evidence.evidence_id : null;
        return loadDiagnoses().then(function () {
          if (id) {
            state.selectedDiagnosisId = id;
          } else if (state.diagnoses.length) {
            state.selectedDiagnosisId = state.diagnoses[state.diagnoses.length - 1].id;
          }
          $("diagnose-status").textContent = "抓取完成";
          if (state.selectedDiagnosisId) {
            selectDiagnosis(state.selectedDiagnosisId);
          } else if (res && res.evidence) {
            state.currentDiagnosis = res;
            renderDiagnosis(res);
          }
        });
      }).catch(function (err) {
        $("btn-diagnose-run").disabled = false;
        $("diagnose-status").textContent = "抓取失败：" + err.message;
        showToast("diagnose 失败：" + err.message, true);
      });
    });
    $("btn-diagnosis-download").addEventListener("click", function () { downloadDiagnosis(); });

    // Audit controls
    $("audit-filter-session").addEventListener("input", function () { renderAuditTable(); });
    $("audit-filter-level").addEventListener("change", function () { renderAuditTable(); });
    $("audit-filter-errors").addEventListener("change", function () { renderAuditTable(); });
    $("audit-pause").addEventListener("change", function (ev) {
      state.auditPaused = ev.target.checked;
      if (!state.auditPaused && state.auditPending.length) {
        state.auditEntries = state.auditPending.concat(state.auditEntries).slice(0, 1000);
        state.auditPending = [];
        renderAuditTable();
      }
      updateAuditPausedBadge();
    });
    $("btn-audit-reset-filters").addEventListener("click", function () {
      $("audit-filter-session").value = "";
      $("audit-filter-level").value = "";
      $("audit-filter-errors").checked = false;
      renderAuditTable();
    });

    // Periodic lightweight overview refresh for uptime/TTLs (memory-only REST)
    setInterval(function () {
      if (state.wsConnected && state.activeTab === "overview") {
        loadOverview();
      }
    }, 5000);

    resizeCanvas();
    if (token) {
      loadOverview();
      connectWs();
    } else {
      showTokenBanner();
    }
  }

  function runDoctor() {
    var backend = $("doctor-backend-select").value || "auto";
    $("doctor-output").textContent = "正在运行自检 doctor --backend " + backend + " …";
    postAction("doctor", { backend: backend }, "", false).then(function (res) {
      $("doctor-output").textContent = JSON.stringify(res, null, 2);
      loadOverview();
    }).catch(function (err) {
      var detail = err.message;
      if (err.body) {
        detail += "\n" + JSON.stringify(err.body, null, 2);
      }
      $("doctor-output").textContent = "自检返回错误：\n" + detail;
      loadOverview();
    });
  }

  document.addEventListener("DOMContentLoaded", init);
})();
