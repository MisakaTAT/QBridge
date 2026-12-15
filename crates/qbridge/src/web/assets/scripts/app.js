import { createApi, Unauthorized } from "./api.js";
import { createSettings } from "./config.js";
import { createLogs } from "./logs.js";
import { createMappings } from "./mappings.js";

(() => {
  const TOKEN_KEY = "qbridge_web_token";
  const PAGES = ["overview", "qq", "onebot", "mappings", "logs", "system"];
  const $ = (id) => document.getElementById(id);
  const esc = (v) =>
    String(v ?? "").replace(
      /[&<>"']/g,
      (c) =>
        ({
          "&": "&amp;",
          "<": "&lt;",
          ">": "&gt;",
          '"': "&quot;",
          "'": "&#39;",
        })[c],
    );
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  let token = sessionStorage.getItem(TOKEN_KEY) || "";
  let status = null;
  let statusTimer;
  let refreshingStatus = false;
  let configResp = null;
  let initSecretMode = "literal";

  const getConfig = () => configResp;
  const api = createApi(() => token);
  const { refreshLogs, resetLogs } = createLogs({
    $,
    api,
    getConfig,
    toLogin,
    toast,
  });
  const { refreshMappings, cancelMappingRequests } = createMappings({
    $,
    esc,
    api,
    getConfig,
    getStatus: () => status,
    toLogin,
    toast,
  });
  const settings = createSettings({
    $,
    esc,
    api,
    toast,
    getConfig,
    toLogin,
    waitForReload,
  });

  let toastTimer = null;
  function toast(msg, isErr = false) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.toggle("bg-red-700", isErr);
    el.classList.toggle("bg-stone-900", !isErr);
    el.classList.remove("opacity-0");
    el.classList.add("opacity-100");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      el.classList.remove("opacity-100");
      el.classList.add("opacity-0");
    }, 3000);
  }

  function showView(name) {
    for (const v of ["login", "init", "app"])
      $("view-" + v).hidden = v !== name;
    clearInterval(statusTimer);
    if (name === "app") {
      statusTimer = setInterval(() => {
        refreshStatus();
        refreshLogs();
      }, 5000);
    } else {
      cancelMappingRequests();
      resetLogs();
      $("log-lines").textContent = "";
    }
  }

  async function waitForReload(pendingBind) {
    for (let i = 0; i < 16; i++) {
      await sleep(i === 0 ? 500 : 400);
      try {
        const s = await api("/api/status");
        if (s.last_error) {
          toast(s.last_error, true);
          break;
        }
        if (
          s.mode === "running" &&
          (!pendingBind || s.web_bind === pendingBind)
        )
          break;
        if (pendingBind && i === 15 && s.mode === "running") {
          toast(`Web 面板当前监听 ${s.web_bind}`);
        }
      } catch (err) {
        if (err instanceof Unauthorized)
          return toLogin("密码已更新，请重新登录。");
        if (pendingBind && i === 15) {
          toast(
            `旧地址不可达，请尝试新配置地址 ${pendingBind} 并检查运行状态`,
            true,
          );
          return;
        }
      }
    }
    try {
      await loadAll();
    } catch (err) {
      loadError(err);
    }
  }

  /* ---------- 概览渲染 ---------- */
  async function refreshStatus() {
    if (
      document.hidden ||
      $("view-app").hidden ||
      !configResp ||
      refreshingStatus
    )
      return;
    const session = token;
    const config = configResp;
    const isCurrent = () => token === session && configResp === config;
    refreshingStatus = true;
    try {
      const next = await api("/api/status", { cache: "no-store" });
      if (!isCurrent()) return;
      status = next;
      renderOverview();
    } catch (err) {
      if (!isCurrent()) return;
      if (err instanceof Unauthorized)
        return toLogin("管理密码已失效，请重新登录。");
      $("side-status-text").textContent = "状态更新失败";
      $("side-dot").className = "w-2 h-2 rounded-full bg-stone-400";
      $("ov-error").hidden = false;
      $("ov-error-text").textContent = err.message;
    } finally {
      refreshingStatus = false;
    }
  }

  document.addEventListener("visibilitychange", refreshStatus);

  function renderOverview() {
    const s = status;
    const c = configResp.config;
    $("side-version").textContent = "v" + s.version;
    const running = s.mode === "running";

    const dot = $("side-dot");
    dot.className =
      "w-2 h-2 rounded-full " +
      (running
        ? s.qq_online
          ? "bg-emerald-500"
          : "bg-amber-500"
        : "bg-stone-400");
    $("side-status-text").textContent = running
      ? s.qq_online
        ? "运行中 · QQ 在线"
        : "运行中 · 连接中"
      : "未运行";

    const problem = s.last_error || configResp.parse_error;
    $("ov-error").hidden = !problem;
    $("ov-error-text").textContent = problem || "";

    const enabledTransports = [];
    if (c.http_enabled) enabledTransports.push(`HTTP (${c.http_bind})`);
    if (c.forward_ws_enabled)
      enabledTransports.push(
        `正向 WS (${c.forward_ws_bind || c.http_bind || "127.0.0.1:5700"})`,
      );
    if (c.reverse_ws.length)
      enabledTransports.push(`反向 WS ×${c.reverse_ws.length}`);
    if (c.http_post.length)
      enabledTransports.push(`HTTP POST ×${c.http_post.length}`);
    $("ov-no-ob11").hidden = enabledTransports.length > 0;

    const rows = [
      [
        "服务状态",
        running
          ? '<span class="text-emerald-700 font-medium">运行中</span>'
          : '<span class="text-amber-700 font-medium">等待配置 / 恢复模式</span>',
      ],
      [
        "QQ 连接",
        running
          ? s.qq_online
            ? '<span class="text-emerald-700 font-medium">已在线</span>'
            : '<span class="text-amber-700">重连中</span>'
          : '<span class="text-stone-400">未启动</span>',
      ],
      [
        "OneBot 接入",
        enabledTransports.length
          ? esc(enabledTransports.join(" · "))
          : '<span class="text-stone-400">全部未启用</span>',
      ],
    ];
    if (running) {
      const botLabel = s.bot_nickname
        ? `${esc(s.bot_nickname)} (${esc(s.self_id)})`
        : esc(s.self_id);
      rows.push(["机器人", botLabel]);
      if (s.identity_stats && s.identity_stats.lookups) {
        const rate = Math.round(
          (s.identity_stats.cache_hits / s.identity_stats.lookups) * 100,
        );
        rows.push([
          "ID 查询统计",
          `${s.identity_stats.lookups} 次 · 缓存命中 ${rate}%`,
        ]);
      }
      const post = s.event_delivery && s.event_delivery.http_post;
      if (post?.targets?.length) {
        rows.push([
          "HTTP POST 上报",
          `消息待确认 ${post.persistent_pending ?? "未知"} · 最长等待 ${post.oldest_wait_secs ?? "未知"} 秒 · 内存队列 ${post.queued}`,
        ]);
        for (const target of post.targets) {
          rows.push([
            `上报目标 ${target.index + 1}`,
            `消息待确认 ${target.persistent_pending ?? "未知"} · 最长等待 ${target.oldest_wait_secs ?? "未知"} 秒 · 内存队列 ${target.queued} · 拒绝 ${target.queue_rejected} · 失败 ${target.retry_exhausted}`,
          ]);
        }
      }
    }
    rows.push([
      "配置文件",
      `<code class="font-mono text-xs text-stone-600">${esc(s.config_path)}</code>`,
    ]);

    $("ov-list").innerHTML = rows
      .map(
        ([k, v]) => `
      <div class="px-6 py-3.5 grid sm:grid-cols-3 gap-2">
        <dt class="text-stone-500">${k}</dt>
        <dd class="sm:col-span-2 text-stone-900 break-all">${v}</dd>
      </div>`,
      )
      .join("");
  }

  /* ---------- 映射管理 ---------- */
  /* ---------- 独立修改密码（主页面） ---------- */
  $("sys-pwd-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const p1 = $("sys-new-pwd").value.trim();
    const p2 = $("sys-confirm-pwd").value.trim();
    if (p1 !== p2) {
      toast("两次输入的密码不一致", true);
      return;
    }
    try {
      await api("/api/auth/change-password", {
        method: "POST",
        body: JSON.stringify({ new_password: p1 }),
      });
      token = p1;
      sessionStorage.setItem(TOKEN_KEY, token);
      $("sys-new-pwd").value = "";
      $("sys-confirm-pwd").value = "";
      toast("密码已更新");
      await loadAll();
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin();
      toast(err.message, true);
    }
  });

  /* ---------- 初始化向导（Step 1 改密码 -> Step 2 QQ 配置） ---------- */
  function showInitStep(step) {
    showView("init");
    $("init-step-1").hidden = step !== 1;
    $("init-step-2").hidden = step !== 2;

    const s1 = $("step-ind-1");
    const s2 = $("step-ind-2");
    if (step === 1) {
      s1.className = "flex items-center gap-2 font-medium text-stone-900";
      s1.querySelector("span").className =
        "w-5 h-5 rounded-full flex items-center justify-center bg-stone-900 text-white text-[11px]";
      s2.className = "flex items-center gap-2 text-stone-400";
      s2.querySelector("span").className =
        "w-5 h-5 rounded-full flex items-center justify-center border border-stone-300 text-[11px]";
      $("init-new-pwd").focus();
    } else {
      s1.className = "flex items-center gap-2 text-stone-500";
      s1.querySelector("span").className =
        "w-5 h-5 rounded-full flex items-center justify-center bg-emerald-600 text-white text-[11px]";
      s2.className = "flex items-center gap-2 font-medium text-stone-900";
      s2.querySelector("span").className =
        "w-5 h-5 rounded-full flex items-center justify-center bg-stone-900 text-white text-[11px]";
      $("init-wh-bind").value =
        configResp.config.qq.webhook_bind || "127.0.0.1:8080";
      $("init-wh-path").value =
        configResp.config.qq.webhook_path || "/qq/webhook";
      $("init-appid").focus();
    }
  }

  $("init-secret-mode-btn").addEventListener("click", () => {
    initSecretMode = initSecretMode === "literal" ? "env" : "literal";
    const isEnv = initSecretMode === "env";
    $("init-secret-val").hidden = isEnv;
    $("init-secret-val").required = !isEnv;
    $("init-secret-env").hidden = !isEnv;
    $("init-secret-env").required = isEnv;
    if (isEnv && !$("init-secret-env").value.trim()) {
      $("init-secret-env").value = "QBRIDGE_QQ_SECRET";
    }
    $("init-secret-mode-btn").textContent = isEnv
      ? "改为直接填写"
      : "改用环境变量";
  });

  $("init-source").addEventListener("change", () => {
    const isWebhook = $("init-source").value === "webhook";
    $("init-gateway-box").hidden = isWebhook;
    $("init-webhook-box").hidden = !isWebhook;
  });

  $("init-pwd-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const p1 = $("init-new-pwd").value.trim();
    const p2 = $("init-confirm-pwd").value.trim();
    $("init-pwd-error").hidden = true;
    if (p1.length < 6) {
      $("init-pwd-error").textContent = "新密码长度至少为 6 位。";
      $("init-pwd-error").hidden = false;
      return;
    }
    if (p1 !== p2) {
      $("init-pwd-error").textContent = "两次输入的密码不一致。";
      $("init-pwd-error").hidden = false;
      return;
    }
    const btn = $("init-pwd-submit");
    btn.disabled = true;
    try {
      await api("/api/auth/change-password", {
        method: "POST",
        body: JSON.stringify({ new_password: p1 }),
      });
      token = p1;
      sessionStorage.setItem(TOKEN_KEY, token);
      $("init-new-pwd").value = "";
      $("init-confirm-pwd").value = "";
      status.must_change_password = false;
      toast("密码已修改，请继续配置 QQ 官方参数");
      showInitStep(2);
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin();
      $("init-pwd-error").textContent = err.message;
      $("init-pwd-error").hidden = false;
    } finally {
      btn.disabled = false;
    }
  });

  $("init-qq-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    $("init-qq-error").hidden = true;
    const c = structuredClone(configResp.config);
    c.http_enabled = false;
    c.forward_ws_enabled = false;
    c.reverse_ws = [];
    c.http_post = [];
    c.qq.app_id = $("init-appid").value.trim();
    c.qq.secret =
      initSecretMode === "env"
        ? { mode: "env", env: $("init-secret-env").value.trim() }
        : {
            mode: "literal",
            value: $("init-secret-val").value,
            configured: false,
          };
    c.qq.source = $("init-source").value;
    c.qq.intents = [...document.querySelectorAll("[data-init-intent]")]
      .filter((cb) => cb.checked)
      .map((cb) => cb.dataset.initIntent);
    c.qq.webhook_bind = $("init-wh-bind").value.trim();
    c.qq.webhook_path = $("init-wh-path").value.trim();
    c.web.enabled = true;

    const btn = $("init-qq-submit");
    btn.disabled = true;
    btn.textContent = "正在启动…";
    try {
      await api("/api/config", { method: "PUT", body: JSON.stringify(c) });
      toast("初始化完成，正在启动 QBridge");
      await waitForReload();
      location.hash = "#overview";
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin();
      $("init-qq-error").textContent = err.message;
      $("init-qq-error").hidden = false;
    } finally {
      btn.disabled = false;
      btn.textContent = "保存并启动";
    }
  });

  /* ---------- 路由与登录 ---------- */
  function route() {
    let page = location.hash.replace("#", "");
    if (!configResp || !PAGES.includes(page)) page = "overview";
    document.querySelectorAll("[data-page]").forEach((el) => {
      el.hidden = el.dataset.page !== page;
    });
    document.querySelectorAll(".nav-link").forEach((a) => {
      const active = a.getAttribute("href") === "#" + page;
      a.classList.toggle("bg-stone-100", active);
      a.classList.toggle("text-stone-900", active);
      a.classList.toggle("font-medium", active);
    });
    if (page === "mappings") return refreshMappings();
    cancelMappingRequests();
    if (page === "logs") {
      resetLogs();
      return refreshLogs();
    }
  }

  window.addEventListener("hashchange", route);

  async function loadAll() {
    const [s, c] = await Promise.all([api("/api/status"), api("/api/config")]);
    sessionStorage.setItem(TOKEN_KEY, token);
    status = s;
    configResp = c;

    if (s.must_change_password) {
      showInitStep(1);
      return;
    }
    if (s.mode === "setup" && c.is_default && !s.config_exists) {
      showInitStep(2);
      return;
    }
    showView("app");
    renderOverview();
    if (!settings.dirty) settings.fillSettings(c.config);
    await route();
  }

  async function toLogin(msg = "") {
    token = "";
    configResp = null;
    $("map-search").value = "";
    sessionStorage.removeItem(TOKEN_KEY);
    $("login-error").hidden = !msg;
    $("login-error").textContent = msg;
    showView("login");
    $("login-password").focus();
    try {
      const h = await (await fetch("/api/health")).json();
      $("login-lead").textContent = h.must_change_password
        ? "输入启动日志中的初始密码开始初始化。"
        : "输入管理密码以继续。";
    } catch (_) {
      $("login-lead").textContent = "无法连接到 QBridge。";
    }
  }

  function loadError(err) {
    if (err instanceof Unauthorized)
      return toLogin("管理密码无效，请重新登录。");
    if (!configResp) return toLogin(err.message || "无法连接到 QBridge。");
    showView("app");
    location.hash = "#overview";
    route();
    $("ov-error").hidden = false;
    $("ov-error-text").textContent = err.message;
  }

  $("login-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const val = $("login-password").value.trim();
    if (!val) return;
    token = val;
    try {
      await loadAll();
      $("login-password").value = "";
    } catch (err) {
      if (err instanceof Unauthorized)
        return toLogin("管理密码无效，请重新登录。");
      toLogin(err.message || "无法连接到 QBridge。");
    }
  });

  $("btn-refresh").addEventListener("click", async () => {
    try {
      await loadAll();
      toast("已刷新");
    } catch (err) {
      loadError(err);
    }
  });

  $("btn-reload").addEventListener("click", async () => {
    try {
      await api("/api/restart", { method: "POST" });
      toast("正在重新加载");
      await waitForReload();
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin();
      toast(err.message, true);
    }
  });

  $("btn-logout").addEventListener("click", () => toLogin());
  $("init-logout").addEventListener("click", () => toLogin());

  (async () => {
    if (!token) return toLogin();
    try {
      await loadAll();
    } catch (err) {
      loadError(err);
    }
  })();
})();
