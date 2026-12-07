(() => {
  const TOKEN_KEY = "qbridge_web_token";
  const PAGES = ["overview", "qq", "onebot", "mappings", "logs", "system"];
  const $ = (id) => document.getElementById(id);
  const esc = (v) => String(v ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  let token = sessionStorage.getItem(TOKEN_KEY) || "";
  let status = null;
  let statusTimer;
  let refreshingStatus = false;
  let refreshingLogs = false;
  let loadedLogs = false;
  let configResp = null;
  const knownPageSize = 50;
  let knownOffset = 0;
  let knownRequest, boundRequest, searchTimer;
  let rws = [];
  let posts = [];
  let dirty = false;
  let initSecretMode = "literal";
  const secrets = {};

  class Unauthorized extends Error {}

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

  async function api(path, opts = {}) {
    const headers = { "Content-Type": "application/json", ...(opts.headers || {}) };
    if (token) headers.Authorization = "Bearer " + token;
    const res = await fetch(path, { ...opts, headers });
    const text = await res.text();
    let data = null;
    try { data = text ? JSON.parse(text) : null; } catch (_) {}
    if (res.status === 401) throw new Unauthorized();
    if (!res.ok) {
      const error = new Error((data && data.error) || text || "HTTP " + res.status);
      error.saved = data?.saved === true;
      throw error;
    }
    return data;
  }

  function showView(name) {
    for (const v of ["login", "init", "app"]) $("view-" + v).hidden = v !== name;
    clearInterval(statusTimer);
    if (name === "app") {
      statusTimer = setInterval(() => {
        refreshStatus();
        refreshLogs();
      }, 5000);
    } else {
      cancelMappingRequests();
      loadedLogs = false;
      $("log-lines").textContent = "";
      $("log-level-save").disabled = true;
    }
  }

  function logsVisible() {
    return location.hash === "#logs" && !document.hidden && !$("view-app").hidden;
  }

  function renderLogLines(log, lines) {
    const content = document.createDocumentFragment();
    for (const [index, line] of lines.entries()) {
      if (index > 0) content.append("\n");
      const prefix = /^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} +)(ERROR|WARN|INFO|DEBUG|TRACE)(?= )/.exec(line);
      if (!prefix) {
        content.append(line);
        continue;
      }
      const level = document.createElement("span");
      level.className = `log-level log-${prefix[2].toLowerCase()}`;
      level.textContent = prefix[2];
      content.append(prefix[1], level, line.slice(prefix[0].length));
    }
    log.replaceChildren(lines.length ? content : "暂无日志");
  }

  async function refreshLogs() {
    if (!logsVisible() || refreshingLogs) return;
    refreshingLogs = true;
    const session = configResp;
    try {
      const data = await api("/api/logs", { cache: "no-store" });
      if (configResp !== session || !logsVisible()) return;
      const log = $("log-lines");
      const scrollTop = log.scrollTop;
      const atBottom = log.scrollHeight - log.clientHeight - scrollTop < 10;
      renderLogLines(log, data.lines);
      log.scrollTop = atBottom ? log.scrollHeight : scrollTop;
      $("log-error").hidden = true;
      if (!loadedLogs) {
        $("log-level").value = data.level;
        $("log-level-save").disabled = false;
        loadedLogs = true;
      }
    } catch (err) {
      if (configResp !== session || !logsVisible()) return;
      if (err instanceof Unauthorized) return toLogin("密码已失效，请重新登录。");
      $("log-error").textContent = err.message;
      $("log-error").hidden = false;
    } finally {
      refreshingLogs = false;
    }
  }

  $("log-level-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const button = $("log-level-save");
    button.disabled = true;
    try {
      const level = $("log-level").value;
      await api("/api/logs/level", { method: "PUT", body: JSON.stringify({ level }) });
      toast("日志级别已生效");
      await refreshLogs();
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin("密码已失效，请重新登录。");
      toast(err.message, true);
    } finally {
      button.disabled = !loadedLogs;
    }
  });

  /* ---------- 密钥字段组件 ---------- */
  function mountSecret(name, field) {
    const host = document.querySelector(`[data-secret="${name}"]`);
    const optional = host.hasAttribute("data-optional");
    const s = {
      host,
      optional,
      defaultEnv: host.dataset.defaultEnv || "",
      mode: field && field.mode === "env" ? "env" : "literal",
      configured: Boolean(field && field.configured),
      cleared: false,
      env: (field && field.env) || "",
    };
    secrets[name] = s;
    renderSecret(s);
  }

  function renderSecret(s) {
    const kept = s.configured && !s.cleared;
    if (s.mode === "env") {
      const envVal = s.env || s.defaultEnv;
      s.host.innerHTML = `
        <input type="text" data-role="env" value="${esc(envVal)}" placeholder="${esc(s.defaultEnv || "环境变量名")}"
          class="w-full h-9 px-3 rounded-lg border border-stone-300 font-mono" />
        <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
          <button type="button" data-act="literal" class="underline hover:text-stone-900 cursor-pointer">改为直接填写</button>
        </div>`;
    } else {
      const ph = kept ? "已设置（留空保持不变）" : (s.optional ? "未设置" : "输入密钥");
      s.host.innerHTML = `
        <input type="password" data-role="value" placeholder="${ph}" autocomplete="new-password"
          class="w-full h-9 px-3 rounded-lg border border-stone-300" />
        <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
          <button type="button" data-act="env" class="underline hover:text-stone-900 cursor-pointer">改用环境变量</button>
          ${kept && s.optional ? '<button type="button" data-act="clear" class="underline text-red-600 cursor-pointer">清除</button>' : ""}
        </div>`;
    }
    s.host.querySelectorAll("[data-act]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const act = btn.dataset.act;
        if (act === "env") {
          s.mode = "env";
          if (!s.env) s.env = s.defaultEnv;
        }
        if (act === "literal") s.mode = "literal";
        if (act === "clear") s.cleared = true;
        renderSecret(s);
        markDirty();
      });
    });
  }

  function readSecret(name) {
    const s = secrets[name];
    if (s.mode === "env") {
      return { mode: "env", env: (s.host.querySelector('[data-role="env"]')?.value || "").trim() };
    }
    const value = s.host.querySelector('[data-role="value"]')?.value || "";
    if (value.trim()) return { mode: "literal", value, configured: false };
    if (s.configured && !s.cleared) return { mode: "literal", value: "", configured: true };
    return s.optional ? { mode: "unset" } : { mode: "literal", value: "", configured: false };
  }

  /* ---------- 反向 WS 与 HTTP POST 列表 ---------- */
  function renderRws() {
    const box = $("list-rws");
    if (!rws.length) {
      box.innerHTML = '<div class="text-xs text-stone-400">未启用（暂无目标）。</div>';
      return;
    }
    box.innerHTML = rws.map((r, i) => `
      <div class="rws-item grid sm:grid-cols-12 gap-2 items-center pt-3 border-t border-stone-100" data-i="${i}">
        <input type="text" data-k="url" value="${esc(r.url)}" placeholder="ws://127.0.0.1:6700/onebot/v11/ws"
          class="sm:col-span-6 h-9 px-3 rounded-lg border border-stone-300 font-mono text-xs" />
        <select data-k="role" class="sm:col-span-3 h-9 px-2 rounded-lg border border-stone-300 bg-white text-xs">
          <option value="universal"${r.role === "universal" ? " selected" : ""}>universal（通用）</option>
          <option value="api"${r.role === "api" ? " selected" : ""}>api（仅动作）</option>
          <option value="event"${r.role === "event" ? " selected" : ""}>event（仅事件）</option>
        </select>
        <input type="number" min="1" data-k="reconnect" value="${esc(r.reconnect_ms || 3000)}" title="重连间隔 ms"
          class="sm:col-span-2 h-9 px-2.5 rounded-lg border border-stone-300 font-mono text-xs" />
        <button type="button" data-del="rws" class="sm:col-span-1 text-xs text-red-600 hover:underline cursor-pointer text-right">删除</button>
      </div>`).join("");
  }

  function renderPosts() {
    const box = $("list-post");
    if (!posts.length) {
      box.innerHTML = '<div class="text-xs text-stone-400">未启用（暂无目标）。</div>';
      return;
    }
    box.innerHTML = posts.map((p, i) => {
      const isEnv = p.secret && p.secret.mode === "env";
      const kept = p.secret && p.secret.mode === "literal" && p.secret.configured;
      const ph = isEnv ? `env: ${p.secret.env}` : (kept ? "密钥已设置（留空不变）" : "签名密钥（可选）");
      return `
      <div class="post-item grid sm:grid-cols-12 gap-2 items-center pt-3 border-t border-stone-100" data-i="${i}">
        <input type="text" data-k="url" value="${esc(p.url)}" placeholder="http://127.0.0.1:5701/"
          class="sm:col-span-5 h-9 px-3 rounded-lg border border-stone-300 font-mono text-xs" />
        <input type="password" data-k="secret" value="${esc(p.newSecret || "")}" placeholder="${esc(ph)}" autocomplete="new-password"
          class="sm:col-span-4 h-9 px-3 rounded-lg border border-stone-300 text-xs" />
        <input type="number" min="1" data-k="timeout" value="${esc(p.timeout_ms || 5000)}" title="超时 ms"
          class="sm:col-span-2 h-9 px-2.5 rounded-lg border border-stone-300 font-mono text-xs" />
        <button type="button" data-del="post" class="sm:col-span-1 text-xs text-red-600 hover:underline cursor-pointer text-right">删除</button>
      </div>`;
    }).join("");
  }

  function syncLists() {
    document.querySelectorAll(".rws-item").forEach((el) => {
      const item = rws[Number(el.dataset.i)];
      item.url = el.querySelector('[data-k="url"]').value.trim();
      item.role = el.querySelector('[data-k="role"]').value;
      item.reconnect_ms = Number(el.querySelector('[data-k="reconnect"]').value) || 3000;
    });
    document.querySelectorAll(".post-item").forEach((el) => {
      const item = posts[Number(el.dataset.i)];
      item.url = el.querySelector('[data-k="url"]').value.trim();
      item.timeout_ms = Number(el.querySelector('[data-k="timeout"]').value) || 5000;
      item.newSecret = el.querySelector('[data-k="secret"]').value;
    });
  }

  document.addEventListener("click", (e) => {
    const del = e.target.closest("[data-del]");
    if (!del) return;
    syncLists();
    const idx = Number(del.closest("[data-i]").dataset.i);
    if (del.dataset.del === "rws") { rws.splice(idx, 1); renderRws(); }
    else { posts.splice(idx, 1); renderPosts(); }
    markDirty();
  });

  $("btn-add-rws").addEventListener("click", () => {
    syncLists();
    rws.push({ url: "ws://127.0.0.1:6700/onebot/v11/ws", role: "universal", reconnect_ms: 3000 });
    renderRws();
    markDirty();
  });

  $("btn-add-post").addEventListener("click", () => {
    syncLists();
    posts.push({ url: "http://127.0.0.1:5701/", timeout_ms: 5000, secret: { mode: "unset" }, source_index: null });
    renderPosts();
    markDirty();
  });

  /* ---------- 表单可见性与回填 ---------- */
  function syncVisibility() {
    const source = $("f-source").value;
    document.querySelectorAll("[data-qq-mode]").forEach((el) => {
      el.hidden = el.dataset.qqMode !== source;
    });
    const shard = $("f-shard-mode").value;
    $("wrap-shard-nums").hidden = shard === "auto";
    $("wrap-shard-id").hidden = shard !== "single";
    $("panel-http").hidden = !$("f-http-on").checked;
    $("panel-fws").hidden = !$("f-fws-on").checked;
    $("f-cmd-get-name").disabled = !$("f-cmd-get").checked;
    $("f-cmd-reg-name").disabled = !$("f-cmd-reg").checked;
  }

  function fillSettings(c) {
    $("f-appid").value = c.qq.app_id || "";
    $("f-group-member-mentions").checked = c.qq.group_member_mentions ?? true;
    $("f-prepend-self-mention-on-group-at").checked = c.qq.prepend_self_mention_on_group_at ?? false;
    mountSecret("qq-secret", c.qq.secret);
    $("f-source").value = c.qq.source || "gateway";
    const intentSet = new Set(c.qq.intents || []);
    document.querySelectorAll("[data-intent]").forEach((cb) => { cb.checked = intentSet.has(cb.dataset.intent); });
    $("f-shard-mode").value = c.qq.shard_mode || "auto";
    $("f-shard-count").value = c.qq.shard_count ?? 1;
    $("f-shard-id").value = c.qq.shard_id ?? 0;
    $("f-wh-bind").value = c.qq.webhook_bind || "127.0.0.1:8080";
    $("f-wh-path").value = c.qq.webhook_path || "/qq/webhook";

    $("f-self-id").value = c.self_id ?? 10000;
    mountSecret("access-token", c.access_token);
    $("f-format").value = c.message_format || "array";
    $("f-heartbeat").value = c.heartbeat_ms ?? 15000;

    $("f-http-on").checked = Boolean(c.http_enabled);
    $("f-http-bind").value = c.http_bind || "127.0.0.1:5700";
    $("f-fws-on").checked = Boolean(c.forward_ws_enabled);
    $("f-fws-bind").value = c.forward_ws_bind || "";

    rws = (c.reverse_ws || []).map((x) => ({ ...x }));
    posts = (c.http_post || []).map((x) => ({ ...x, newSecret: "" }));
    renderRws();
    renderPosts();

    $("f-id-mode").value = c.identity.mode || "hash";
    $("f-salt").value = c.identity.salt || "qbridge";
    $("f-bits").value = c.identity.bits ?? 52;
    $("f-mapfile").value = c.identity.mapping_file || "data/mappings.toml";
    $("f-cmd-get").checked = Boolean(c.identity.commands.get_openid);
    $("f-cmd-get-name").value = c.identity.commands.get_openid_command || "/getopenid";
    $("f-cmd-reg").checked = Boolean(c.identity.commands.register_mapping);
    $("f-cmd-reg-name").value = c.identity.commands.register_mapping_command || "/registermapping";
    $("f-cmd-self").checked = Boolean(c.identity.commands.allow_self_mapping);
    $("f-admins").value = (c.identity.commands.admin_openids || []).join("\n");

    $("f-web-on").checked = Boolean(c.web.enabled);
    $("f-web-bind").value = c.web.bind || "127.0.0.1:5780";
    mountSecret("image-download-proxy", c.image_download_proxy);
    $("f-image-domains").value = (c.image_force_upload_domains || []).join("\n");
    $("f-image-memory").value = c.image_memory_budget_mib;

    $("f-storage").value = c.storage_path || "data/qbridge.sqlite";
    $("f-body").value = c.limits.max_body_bytes;
    $("f-ws").value = c.limits.max_ws_bytes;
    $("f-queue").value = c.limits.queue_capacity;
    $("f-rate").value = c.limits.rate_limit_ms;
    $("f-c-inbound").value = c.cache.inbound_ttl_secs;
    $("f-c-sent").value = c.cache.sent_ttl_secs;
    $("f-c-profile").value = c.cache.profile_ttl_secs;
    $("f-c-stream").value = c.cache.stream_ttl_secs;
    $("f-c-cleanup").value = c.cache.cleanup_interval_secs;
    $("f-c-image-url").value = c.cache.image_url_ttl_secs;
    $("f-c-material-sync").value = c.cache.media_image_sync_interval_secs;

    syncVisibility();
    setDirty(false);
  }

  function collectSettings() {
    syncLists();
    const base = configResp.config;
    return {
      self_id: Number($("f-self-id").value),
      message_format: $("f-format").value,
      heartbeat_ms: Number($("f-heartbeat").value),
      access_token: readSecret("access-token"),
      http_enabled: $("f-http-on").checked,
      http_bind: $("f-http-bind").value.trim(),
      forward_ws_enabled: $("f-fws-on").checked,
      forward_ws_bind: $("f-fws-bind").value.trim(),
      reverse_ws: rws.filter((x) => x.url).map((x) => ({ url: x.url, role: x.role, reconnect_ms: x.reconnect_ms || 3000 })),
      http_post: posts.filter((x) => x.url).map((x) => {
        let secret = x.secret || { mode: "unset" };
        if (x.newSecret && x.newSecret.trim()) {
          secret = { mode: "literal", value: x.newSecret, configured: false };
        }
        return { url: x.url, timeout_ms: x.timeout_ms || 5000, secret, source_index: x.source_index ?? null };
      }),
      qq: {
        app_id: $("f-appid").value.trim(),
        group_member_mentions: $("f-group-member-mentions").checked,
        prepend_self_mention_on_group_at: $("f-prepend-self-mention-on-group-at").checked,
        secret: readSecret("qq-secret"),
        source: $("f-source").value,
        intents: [...document.querySelectorAll("[data-intent]")].filter((cb) => cb.checked).map((cb) => cb.dataset.intent),
        shard_mode: $("f-shard-mode").value,
        shard_count: Number($("f-shard-count").value) || 1,
        shard_id: Number($("f-shard-id").value) || 0,
        webhook_bind: $("f-wh-bind").value.trim(),
        webhook_path: $("f-wh-path").value.trim(),
      },
      image_download_proxy: readSecret("image-download-proxy"),
      image_force_upload_domains: $("f-image-domains").value.split(/[\n,]/).map((s) => s.trim()).filter(Boolean),
      image_memory_budget_mib: Number($("f-image-memory").value),
      storage_path: $("f-storage").value.trim(),
      identity: {
        mode: $("f-id-mode").value,
        salt: $("f-salt").value,
        bits: Number($("f-bits").value),
        mapping_file: $("f-mapfile").value.trim(),
        commands: {
          get_openid: $("f-cmd-get").checked,
          get_openid_command: $("f-cmd-get-name").value.trim(),
          register_mapping: $("f-cmd-reg").checked,
          register_mapping_command: $("f-cmd-reg-name").value.trim(),
          allow_self_mapping: $("f-cmd-self").checked,
          admin_openids: $("f-admins").value.split(/[\n,]/).map((s) => s.trim()).filter(Boolean),
        },
      },
      limits: {
        max_body_bytes: Number($("f-body").value),
        max_ws_bytes: Number($("f-ws").value),
        queue_capacity: Number($("f-queue").value),
        rate_limit_ms: Number($("f-rate").value),
      },
      cache: {
        inbound_ttl_secs: Number($("f-c-inbound").value),
        sent_ttl_secs: Number($("f-c-sent").value),
        profile_ttl_secs: Number($("f-c-profile").value),
        stream_ttl_secs: Number($("f-c-stream").value),
        cleanup_interval_secs: Number($("f-c-cleanup").value),
        image_url_ttl_secs: Number($("f-c-image-url").value),
        media_image_sync_interval_secs: Number($("f-c-material-sync").value),
      },
      web: {
        enabled: $("f-web-on").checked,
        bind: $("f-web-bind").value.trim() || base.web.bind,
        token: base.web.token || { mode: "unset" },
      },
    };
  }

  function setDirty(v) {
    dirty = v;
    $("savebar").hidden = !v;
    if (v) {
      $("savebar-msg").textContent = "有未保存的配置修改";
      $("savebar-msg").className = "text-xs text-stone-500";
    }
  }

  function markDirty() { if (!dirty) setDirty(true); }

  $("settings-root").addEventListener("input", (e) => {
    if (e.target.closest("#map-form, #sys-pwd-form, #map-search")) return;
    markDirty();
  });
  $("settings-root").addEventListener("change", (e) => {
    if (e.target.closest("#map-form, #sys-pwd-form, #map-search")) return;
    syncVisibility();
    markDirty();
  });

  $("btn-discard").addEventListener("click", () => fillSettings(configResp.config));

  $("btn-validate").addEventListener("click", async () => {
    try {
      await api("/api/config/validate", { method: "POST", body: JSON.stringify(collectSettings()) });
      toast("配置校验通过");
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin("密码已失效，请重新登录。");
      toast("校验失败：" + err.message, true);
    }
  });

  $("btn-save").addEventListener("click", async () => {
    const prevBind = configResp?.config?.web?.bind;
    const dto = collectSettings();
    if (!dto.web.enabled && !confirm("关闭 Web 面板后将无法访问此页面，确定继续？")) return;
    const btn = $("btn-save");
    btn.disabled = true;
    try {
      const res = await api("/api/config", { method: "PUT", body: JSON.stringify(dto) });
      setDirty(false);
      if (!res.web_enabled) {
        toast("已保存，Web 面板即将关闭");
        return;
      }
      toast("配置已保存，正在重载");
      const pendingBind = res.web_bind !== prevBind ? res.web_bind : undefined;
      await waitForReload(pendingBind);
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin("密码已失效，请重新登录。");
      if (err.saved) {
        setDirty(false);
        return toast(err.message, true);
      }
      $("savebar-msg").textContent = "保存失败：" + err.message;
      $("savebar-msg").className = "text-xs text-red-600";
    } finally {
      btn.disabled = false;
    }
  });

  async function waitForReload(pendingBind) {
    for (let i = 0; i < 16; i++) {
      await sleep(i === 0 ? 500 : 400);
      try {
        const s = await api("/api/status");
        if (s.last_error) {
          toast(s.last_error, true);
          break;
        }
        if (s.mode === "running" && (!pendingBind || s.web_bind === pendingBind)) break;
        if (pendingBind && i === 15 && s.mode === "running") {
          toast(`Web 面板当前监听 ${s.web_bind}`);
        }
      } catch (err) {
        if (err instanceof Unauthorized) return toLogin("密码已更新，请重新登录。");
        if (pendingBind && i === 15) {
          toast(`旧地址不可达，请尝试新配置地址 ${pendingBind} 并检查运行状态`, true);
          return;
        }
      }
    }
    try { await loadAll(); } catch (err) { loadError(err); }
  }

  /* ---------- 概览渲染 ---------- */
  async function refreshStatus() {
    if (document.hidden || $("view-app").hidden || !configResp || refreshingStatus) return;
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
      if (err instanceof Unauthorized) return toLogin("管理密码已失效，请重新登录。");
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
    dot.className = "w-2 h-2 rounded-full " + (running ? (s.qq_online ? "bg-emerald-500" : "bg-amber-500") : "bg-stone-400");
    $("side-status-text").textContent = running ? (s.qq_online ? "运行中 · QQ 在线" : "运行中 · 连接中") : "未运行";

    const problem = s.last_error || configResp.parse_error;
    $("ov-error").hidden = !problem;
    $("ov-error-text").textContent = problem || "";

    const enabledTransports = [];
    if (c.http_enabled) enabledTransports.push(`HTTP (${c.http_bind})`);
    if (c.forward_ws_enabled) enabledTransports.push(`正向 WS (${c.forward_ws_bind || c.http_bind || "127.0.0.1:5700"})`);
    if (c.reverse_ws.length) enabledTransports.push(`反向 WS ×${c.reverse_ws.length}`);
    if (c.http_post.length) enabledTransports.push(`HTTP POST ×${c.http_post.length}`);
    $("ov-no-ob11").hidden = enabledTransports.length > 0;

    const rows = [
      ["服务状态", running ? '<span class="text-emerald-700 font-medium">运行中</span>' : '<span class="text-amber-700 font-medium">等待配置 / 恢复模式</span>'],
      ["QQ 连接", running ? (s.qq_online ? '<span class="text-emerald-700 font-medium">已在线</span>' : '<span class="text-amber-700">重连中</span>') : '<span class="text-stone-400">未启动</span>'],
      ["OneBot 接入", enabledTransports.length ? esc(enabledTransports.join(" · ")) : '<span class="text-stone-400">全部未启用</span>'],
    ];
    if (running) {
      const botLabel = s.bot_nickname ? `${esc(s.bot_nickname)} (${esc(s.self_id)})` : esc(s.self_id);
      rows.push(["机器人", botLabel]);
      if (s.identity_stats && s.identity_stats.lookups) {
        const rate = Math.round((s.identity_stats.cache_hits / s.identity_stats.lookups) * 100);
        rows.push(["ID 查询统计", `${s.identity_stats.lookups} 次 · 缓存命中 ${rate}%`]);
      }
      const post = s.event_delivery && s.event_delivery.http_post;
      if (post && (post.queued || post.queue_rejected || post.retry_exhausted)) {
        rows.push(["HTTP POST 队列", `等待 ${post.queued} · 拒绝 ${post.queue_rejected} · 失败 ${post.retry_exhausted}`]);
      }
    }
    rows.push(["配置文件", `<code class="font-mono text-xs text-stone-600">${esc(s.config_path)}</code>`]);

    $("ov-list").innerHTML = rows.map(([k, v]) => `
      <div class="px-6 py-3.5 grid sm:grid-cols-3 gap-2">
        <dt class="text-stone-500">${k}</dt>
        <dd class="sm:col-span-2 text-stone-900 break-all">${v}</dd>
      </div>`).join("");
  }

  /* ---------- 映射管理 ---------- */
  function renderMappings(mappings) {
    $("map-file").textContent = mappings.mapping_file;
    const bound = [
      ...(mappings.groups || []).map((x) => ({ ...x, kind: "group" })),
      ...(mappings.users || []).map((x) => ({ ...x, kind: "user" })),
    ];
    $("map-bound").innerHTML = bound.length
      ? bound.map((x) => `
        <tr>
          <td class="py-2.5 pr-3 text-xs text-stone-600">${x.kind === "group" ? "群" : "用户"}</td>
          <td class="py-2.5 pr-3 font-mono text-xs font-medium">${esc(x.id)}</td>
          <td class="py-2.5 pr-3 font-mono text-xs text-stone-500 break-all">${esc(x.openid)}</td>
          <td class="py-2.5 text-right">
            <button type="button" data-unbind data-kind="${x.kind}" data-openid="${esc(x.openid)}"
              class="text-xs text-red-600 hover:underline cursor-pointer">解绑</button>
          </td>
        </tr>`).join("")
      : '<tr><td colspan="4" class="py-6 text-center text-xs text-stone-400">暂无自定义映射</td></tr>';
  }

  function mappingRowMessage(text) {
    return `<tr><td colspan="4" class="py-6 text-center text-xs text-stone-500">${esc(text)}</td></tr>`;
  }

  function renderKnown(list, emptyMsg) {
    $("map-known").innerHTML = list.length
      ? list.map((x) => {
        const k = x.kind === "group" ? "group" : "user";
        return `
        <tr>
          <td class="py-2.5 pr-3 text-xs text-stone-600">${k === "group" ? "群" : "用户"}</td>
          <td class="py-2.5 pr-3 font-mono text-xs">${esc(x.entity_id)}</td>
          <td class="py-2.5 pr-3 font-mono text-xs text-stone-500 break-all">${esc(x.openid)}</td>
          <td class="py-2.5 text-right">
            <button type="button" data-fill data-kind="${k}" data-openid="${esc(x.openid)}"
              class="text-xs text-stone-900 underline cursor-pointer">填入绑定</button>
          </td>
        </tr>`;
      }).join("")
      : mappingRowMessage(emptyMsg);
  }

  function mappingsVisible() {
    return !$("view-app").hidden && configResp && location.hash === "#mappings";
  }

  function cancelMappingRequests() {
    clearTimeout(searchTimer);
    knownRequest?.abort();
    boundRequest?.abort();
  }

  async function loadBound() {
    boundRequest?.abort();
    boundRequest = new AbortController();
    const { signal } = boundRequest;
    $("map-file").textContent = "—";
    $("map-bound").innerHTML = mappingRowMessage("正在加载映射…");
    try {
      const mappings = await api("/api/mappings?include_known=false", { signal });
      if (!signal.aborted) renderMappings(mappings);
    } catch (err) {
      if (signal.aborted) return;
      if (err instanceof Unauthorized) return toLogin();
      $("map-bound").innerHTML = mappingRowMessage(err.message);
    }
  }

  async function loadKnown(offset = 0) {
    clearTimeout(searchTimer);
    knownRequest?.abort();
    if (!mappingsVisible()) return;
    knownRequest = new AbortController();
    const { signal } = knownRequest;
    const q = $("map-search").value.trim();
    const params = new URLSearchParams({ q, offset, limit: knownPageSize });
    knownOffset = offset;
    $("map-prev").disabled = $("map-next").disabled = true;
    $("map-range").textContent = "";
    $("map-known").innerHTML = mappingRowMessage("正在加载身份…");
    try {
      const page = await api("/api/mappings/identities?" + params, { signal });
      if (signal.aborted) return;
      const rows = page.known_identities;
      const empty = status.mode !== "running" ? "服务运行后可见"
        : (q || offset ? "没有匹配的记录" : "收到消息后将自动显示见过的 OpenID");
      renderKnown(rows, empty);
      if (rows.length) $("map-range").textContent = `第 ${offset + 1}–${offset + rows.length} 条`;
      $("map-next").disabled = !page.has_more;
    } catch (err) {
      if (signal.aborted) return;
      if (err instanceof Unauthorized) return toLogin();
      $("map-known").innerHTML = mappingRowMessage(err.message);
    }
    $("map-prev").disabled = offset === 0;
  }

  async function refreshMappings() {
    if (mappingsVisible()) await Promise.all([loadBound(), loadKnown()]);
  }

  $("map-search").addEventListener("input", () => {
    knownRequest?.abort();
    clearTimeout(searchTimer);
    $("map-prev").disabled = $("map-next").disabled = true;
    searchTimer = setTimeout(() => loadKnown(), 250);
  });
  $("map-prev").addEventListener("click", () => loadKnown(Math.max(0, knownOffset - knownPageSize)));
  $("map-next").addEventListener("click", () => loadKnown(knownOffset + knownPageSize));

  document.querySelector('[data-page="mappings"]').addEventListener("click", async (e) => {
    const fill = e.target.closest("[data-fill]");
    if (fill) {
      $("map-kind").value = fill.dataset.kind;
      $("map-openid").value = fill.dataset.openid;
      $("map-id").value = "";
      $("map-id").focus();
      return;
    }
    const unbind = e.target.closest("[data-unbind]");
    if (unbind) {
      if (!confirm("确定解除这条自定义映射吗？")) return;
      try {
        await api("/api/mappings", {
          method: "DELETE",
          body: JSON.stringify({ kind: unbind.dataset.kind, openid: unbind.dataset.openid }),
        });
        toast("已解除映射");
        await refreshMappings();
      } catch (err) {
        if (err instanceof Unauthorized) return toLogin();
        toast(err.message, true);
      }
    }
  });

  $("map-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    try {
      await api("/api/mappings", {
        method: "POST",
        body: JSON.stringify({
          kind: $("map-kind").value,
          openid: $("map-openid").value.trim(),
          id: Number($("map-id").value),
        }),
      });
      $("map-openid").value = "";
      $("map-id").value = "";
      toast("绑定已生效");
      await refreshMappings();
    } catch (err) {
      if (err instanceof Unauthorized) return toLogin();
      toast(err.message, true);
    }
  });

  /* ---------- 独立修改密码（主页面） ---------- */
  $("sys-pwd-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const p1 = $("sys-new-pwd").value.trim();
    const p2 = $("sys-confirm-pwd").value.trim();
    if (p1 !== p2) { toast("两次输入的密码不一致", true); return; }
    try {
      await api("/api/auth/change-password", { method: "POST", body: JSON.stringify({ new_password: p1 }) });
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
      s1.querySelector("span").className = "w-5 h-5 rounded-full flex items-center justify-center bg-stone-900 text-white text-[11px]";
      s2.className = "flex items-center gap-2 text-stone-400";
      s2.querySelector("span").className = "w-5 h-5 rounded-full flex items-center justify-center border border-stone-300 text-[11px]";
      $("init-new-pwd").focus();
    } else {
      s1.className = "flex items-center gap-2 text-stone-500";
      s1.querySelector("span").className = "w-5 h-5 rounded-full flex items-center justify-center bg-emerald-600 text-white text-[11px]";
      s2.className = "flex items-center gap-2 font-medium text-stone-900";
      s2.querySelector("span").className = "w-5 h-5 rounded-full flex items-center justify-center bg-stone-900 text-white text-[11px]";
      $("init-wh-bind").value = configResp.config.qq.webhook_bind || "127.0.0.1:8080";
      $("init-wh-path").value = configResp.config.qq.webhook_path || "/qq/webhook";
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
    $("init-secret-mode-btn").textContent = isEnv ? "改为直接填写" : "改用环境变量";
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
      await api("/api/auth/change-password", { method: "POST", body: JSON.stringify({ new_password: p1 }) });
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
    c.qq.secret = initSecretMode === "env"
      ? { mode: "env", env: $("init-secret-env").value.trim() }
      : { mode: "literal", value: $("init-secret-val").value, configured: false };
    c.qq.source = $("init-source").value;
    c.qq.intents = [...document.querySelectorAll("[data-init-intent]")].filter((cb) => cb.checked).map((cb) => cb.dataset.initIntent);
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
    document.querySelectorAll("[data-page]").forEach((el) => { el.hidden = el.dataset.page !== page; });
    document.querySelectorAll(".nav-link").forEach((a) => {
      const active = a.getAttribute("href") === "#" + page;
      a.classList.toggle("bg-stone-100", active);
      a.classList.toggle("text-stone-900", active);
      a.classList.toggle("font-medium", active);
    });
    if (page === "mappings") return refreshMappings();
    cancelMappingRequests();
    if (page === "logs") {
      loadedLogs = false;
      $("log-level-save").disabled = true;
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
    if (!dirty) fillSettings(c.config);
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
    if (err instanceof Unauthorized) return toLogin("管理密码无效，请重新登录。");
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
      loadError(err);
    }
  });

  $("btn-refresh").addEventListener("click", async () => {
    try { await loadAll(); toast("已刷新"); } catch (err) { loadError(err); }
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
    try { await loadAll(); } catch (err) { loadError(err); }
  })();
})();
