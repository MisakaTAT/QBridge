import { Unauthorized } from "./api.js";

export function createSettings({
  $,
  esc,
  api,
  toast,
  getConfig,
  toLogin,
  waitForReload,
}) {
  let rws = [];
  let posts = [];
  let dirty = false;
  const secrets = {};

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
      const ph = kept
        ? "已设置（留空保持不变）"
        : s.optional
          ? "未设置"
          : "输入密钥";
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
      return {
        mode: "env",
        env: (s.host.querySelector('[data-role="env"]')?.value || "").trim(),
      };
    }
    const value = s.host.querySelector('[data-role="value"]')?.value || "";
    if (value.trim()) return { mode: "literal", value, configured: false };
    if (s.configured && !s.cleared)
      return { mode: "literal", value: "", configured: true };
    return s.optional
      ? { mode: "unset" }
      : { mode: "literal", value: "", configured: false };
  }

  /* ---------- 反向 WS 与 HTTP POST 列表 ---------- */
  function renderRws() {
    const box = $("list-rws");
    if (!rws.length) {
      box.innerHTML =
        '<div class="text-xs text-stone-400">未启用（暂无目标）。</div>';
      return;
    }
    box.innerHTML = rws
      .map(
        (r, i) => `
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
      </div>`,
      )
      .join("");
  }

  const MAX_I64 = 9223372036854775807n;

  function isPositiveI64(raw) {
    if (!/^\d+$/.test(raw)) return false;
    const value = BigInt(raw);
    return value >= 1n && value <= MAX_I64;
  }

  function normalizePost(x) {
    const field = x.secret || { mode: "unset" };
    return {
      url: x.url || "",
      timeout_ms: x.timeout_ms || 5000,
      source_index: x.source_index ?? null,
      secretMode: field.mode === "env" ? "env" : "literal",
      secretConfigured: Boolean(field.mode === "literal" && field.configured),
      secretCleared: false,
      secretEnv: field.mode === "env" ? field.env || "" : "",
      newSecret: "",
    };
  }

  function renderPosts() {
    const box = $("list-post");
    if (!posts.length) {
      box.innerHTML =
        '<div class="text-xs text-stone-400">未启用（暂无目标）。</div>';
      return;
    }
    box.innerHTML = posts
      .map((p, i) => {
        const isEnv = p.secretMode === "env";
        const kept = p.secretConfigured && !p.secretCleared;
        const secretControl = isEnv
          ? `<input type="text" data-k="secret-env" value="${esc(p.secretEnv || "")}" placeholder="环境变量名（如 QBRIDGE_POST_SECRET）"
               class="w-full h-9 px-3 rounded-lg border border-stone-300 font-mono text-xs" />
             <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
               <button type="button" data-post-act="literal" class="underline hover:text-stone-900 cursor-pointer">改为直接填写</button>
               <button type="button" data-post-act="clear" class="underline text-red-600 cursor-pointer">清除</button>
             </div>`
          : `<input type="password" data-k="secret" value="${esc(p.newSecret || "")}" placeholder="${esc(kept ? "密钥已设置（留空不变）" : "签名密钥（可选）")}" autocomplete="new-password"
               class="w-full h-9 px-3 rounded-lg border border-stone-300 text-xs" />
             <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
               <button type="button" data-post-act="env" class="underline hover:text-stone-900 cursor-pointer">改用环境变量</button>
               ${kept ? '<button type="button" data-post-act="clear" class="underline text-red-600 cursor-pointer">清除</button>' : ""}
             </div>`;
        return `
      <div class="post-item grid sm:grid-cols-12 gap-2 items-start pt-3 border-t border-stone-100" data-i="${i}">
        <input type="text" data-k="url" value="${esc(p.url)}" placeholder="http://127.0.0.1:5701/"
          class="sm:col-span-5 h-9 px-3 rounded-lg border border-stone-300 font-mono text-xs" />
        <div class="sm:col-span-4">${secretControl}</div>
        <input type="number" min="1" data-k="timeout" value="${esc(p.timeout_ms || 5000)}" title="超时 ms"
          class="sm:col-span-2 h-9 px-2.5 rounded-lg border border-stone-300 font-mono text-xs" />
        <button type="button" data-del="post" class="sm:col-span-1 h-9 text-xs text-red-600 hover:underline cursor-pointer text-right">删除</button>
      </div>`;
      })
      .join("");
  }

  function syncLists() {
    document.querySelectorAll(".rws-item").forEach((el) => {
      const item = rws[Number(el.dataset.i)];
      item.url = el.querySelector('[data-k="url"]').value.trim();
      item.role = el.querySelector('[data-k="role"]').value;
      item.reconnect_ms =
        Number(el.querySelector('[data-k="reconnect"]').value) || 3000;
    });
    document.querySelectorAll(".post-item").forEach((el) => {
      const item = posts[Number(el.dataset.i)];
      item.url = el.querySelector('[data-k="url"]').value.trim();
      item.timeout_ms =
        Number(el.querySelector('[data-k="timeout"]').value) || 5000;
      if (item.secretMode === "env") {
        item.secretEnv =
          el.querySelector('[data-k="secret-env"]')?.value.trim() || "";
      } else {
        item.newSecret = el.querySelector('[data-k="secret"]')?.value || "";
      }
    });
  }

  document.addEventListener("click", (e) => {
    const postAct = e.target.closest("[data-post-act]");
    if (postAct) {
      syncLists();
      const idx = Number(postAct.closest("[data-i]").dataset.i);
      const item = posts[idx];
      const act = postAct.dataset.postAct;
      if (act === "env") {
        item.secretMode = "env";
        item.secretCleared = false;
      } else if (act === "literal") {
        item.secretMode = "literal";
      } else if (act === "clear") {
        item.secretMode = "literal";
        item.secretCleared = true;
        item.secretEnv = "";
        item.newSecret = "";
      }
      renderPosts();
      markDirty();
      return;
    }
    const del = e.target.closest("[data-del]");
    if (!del) return;
    syncLists();
    const idx = Number(del.closest("[data-i]").dataset.i);
    if (del.dataset.del === "rws") {
      rws.splice(idx, 1);
      renderRws();
    } else {
      posts.splice(idx, 1);
      renderPosts();
    }
    markDirty();
  });

  $("btn-add-rws").addEventListener("click", () => {
    syncLists();
    rws.push({
      url: "ws://127.0.0.1:6700/onebot/v11/ws",
      role: "universal",
      reconnect_ms: 3000,
    });
    renderRws();
    markDirty();
  });

  $("btn-add-post").addEventListener("click", () => {
    syncLists();
    posts.push(
      normalizePost({
        url: "http://127.0.0.1:5701/",
        timeout_ms: 5000,
        secret: { mode: "unset" },
        source_index: null,
      }),
    );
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
    $("f-prepend-self-mention-on-group-at").checked =
      c.qq.prepend_self_mention_on_group_at ?? false;
    mountSecret("qq-secret", c.qq.secret);
    $("f-source").value = c.qq.source || "gateway";
    const intentSet = new Set(c.qq.intents || []);
    document.querySelectorAll("[data-intent]").forEach((cb) => {
      cb.checked = intentSet.has(cb.dataset.intent);
    });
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
    posts = (c.http_post || []).map(normalizePost);
    renderRws();
    renderPosts();

    $("f-id-mode").value = c.identity.mode || "hash";
    $("f-salt").value = c.identity.salt || "qbridge";
    $("f-bits").value = c.identity.bits ?? 52;
    $("f-mapfile").value = c.identity.mapping_file || "data/mappings.toml";
    $("f-cmd-get").checked = Boolean(c.identity.commands.get_openid);
    $("f-cmd-get-name").value =
      c.identity.commands.get_openid_command || "/getopenid";
    $("f-cmd-reg").checked = Boolean(c.identity.commands.register_mapping);
    $("f-cmd-reg-name").value =
      c.identity.commands.register_mapping_command || "/registermapping";
    $("f-cmd-self").checked = Boolean(c.identity.commands.allow_self_mapping);
    $("f-admins").value = (c.identity.commands.admin_openids || []).join("\n");

    $("f-web-on").checked = Boolean(c.web.enabled);
    $("f-web-bind").value = c.web.bind || "127.0.0.1:5780";
    mountSecret("image-download-proxy", c.image_download_proxy);
    $("f-image-domains").value = (c.image_force_upload_domains || []).join(
      "\n",
    );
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
    const base = getConfig().config;
    return {
      self_id: $("f-self-id").value.trim(),
      message_format: $("f-format").value,
      heartbeat_ms: Number($("f-heartbeat").value),
      access_token: readSecret("access-token"),
      http_enabled: $("f-http-on").checked,
      http_bind: $("f-http-bind").value.trim(),
      forward_ws_enabled: $("f-fws-on").checked,
      forward_ws_bind: $("f-fws-bind").value.trim(),
      reverse_ws: rws
        .filter((x) => x.url)
        .map((x) => ({
          url: x.url,
          role: x.role,
          reconnect_ms: x.reconnect_ms || 3000,
        })),
      http_post: posts
        .filter((x) => x.url)
        .map((x) => {
          let secret;
          if (x.secretMode === "env") {
            secret = x.secretEnv
              ? { mode: "env", env: x.secretEnv }
              : { mode: "unset" };
          } else if (x.newSecret && x.newSecret.trim()) {
            secret = { mode: "literal", value: x.newSecret, configured: false };
          } else if (x.secretConfigured && !x.secretCleared) {
            secret = { mode: "literal", value: "", configured: true };
          } else {
            secret = { mode: "unset" };
          }
          return {
            url: x.url,
            timeout_ms: x.timeout_ms || 5000,
            secret,
            source_index: x.source_index ?? null,
          };
        }),
      qq: {
        app_id: $("f-appid").value.trim(),
        group_member_mentions: $("f-group-member-mentions").checked,
        prepend_self_mention_on_group_at: $(
          "f-prepend-self-mention-on-group-at",
        ).checked,
        secret: readSecret("qq-secret"),
        source: $("f-source").value,
        intents: [...document.querySelectorAll("[data-intent]")]
          .filter((cb) => cb.checked)
          .map((cb) => cb.dataset.intent),
        shard_mode: $("f-shard-mode").value,
        shard_count: Number($("f-shard-count").value) || 1,
        shard_id: Number($("f-shard-id").value) || 0,
        webhook_bind: $("f-wh-bind").value.trim(),
        webhook_path: $("f-wh-path").value.trim(),
      },
      image_download_proxy: readSecret("image-download-proxy"),
      image_force_upload_domains: $("f-image-domains")
        .value.split(/[\n,]/)
        .map((s) => s.trim())
        .filter(Boolean),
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
          admin_openids: $("f-admins")
            .value.split(/[\n,]/)
            .map((s) => s.trim())
            .filter(Boolean),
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

  function markDirty() {
    if (!dirty) setDirty(true);
  }

  $("settings-root").addEventListener("input", (e) => {
    if (e.target.closest("#map-form, #sys-pwd-form, #map-search")) return;
    markDirty();
  });
  $("settings-root").addEventListener("change", (e) => {
    if (e.target.closest("#map-form, #sys-pwd-form, #map-search")) return;
    syncVisibility();
    markDirty();
  });

  $("btn-discard").addEventListener("click", () =>
    fillSettings(getConfig().config),
  );

  $("btn-validate").addEventListener("click", async () => {
    const dto = collectSettings();
    if (!isPositiveI64(dto.self_id)) {
      return toast(
        "校验失败：机器人自身 ID 必须为 1 至 9223372036854775807 的正整数",
        true,
      );
    }
    try {
      await api("/api/config/validate", {
        method: "POST",
        body: JSON.stringify(dto),
      });
      toast("配置校验通过");
    } catch (err) {
      if (err instanceof Unauthorized)
        return toLogin("密码已失效，请重新登录。");
      toast("校验失败：" + err.message, true);
    }
  });

  $("btn-save").addEventListener("click", async () => {
    const prevBind = getConfig()?.config?.web?.bind;
    const dto = collectSettings();
    if (!isPositiveI64(dto.self_id)) {
      $("savebar-msg").textContent =
        "保存失败：机器人自身 ID 必须为 1 至 9223372036854775807 的正整数";
      $("savebar-msg").className = "text-xs text-red-600";
      return;
    }
    if (
      !dto.web.enabled &&
      !confirm("关闭 Web 面板后将无法访问此页面，确定继续？")
    )
      return;
    const btn = $("btn-save");
    btn.disabled = true;
    try {
      const res = await api("/api/config", {
        method: "PUT",
        body: JSON.stringify(dto),
      });
      setDirty(false);
      if (!res.web_enabled) {
        toast("已保存，Web 面板即将关闭");
        return;
      }
      toast("配置已保存，正在重载");
      const pendingBind = res.web_bind !== prevBind ? res.web_bind : undefined;
      await waitForReload(pendingBind);
    } catch (err) {
      if (err instanceof Unauthorized)
        return toLogin("密码已失效，请重新登录。");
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

  return {
    fillSettings,
    get dirty() {
      return dirty;
    },
  };
}
