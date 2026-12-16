export function createSecretState(field, options = {}) {
  const optional = Boolean(options.optional);
  const defaultEnv = options.defaultEnv || "";
  const isEnv = field?.mode === "env";
  return {
    optional,
    defaultEnv,
    mode: isEnv ? "env" : "literal",
    configured: Boolean(field && field.mode === "literal" && field.configured),
    cleared: false,
    env: isEnv ? field.env || "" : "",
    value: "",
  };
}

export function applySecretAction(state, act) {
  if (act === "env") {
    state.mode = "env";
    state.cleared = false;
    if (!state.env && state.defaultEnv) state.env = state.defaultEnv;
  } else if (act === "literal") {
    state.mode = "literal";
  } else if (act === "clear" && state.optional) {
    state.mode = "literal";
    state.cleared = true;
    state.env = "";
    state.value = "";
  }
  return state;
}

export function syncSecretFromDom(state, root) {
  if (!root) return state;
  if (state.mode === "env") {
    const input = root.querySelector('[data-secret-role="env"]');
    if (input) state.env = input.value;
  } else {
    const input = root.querySelector('[data-secret-role="value"]');
    if (input) state.value = input.value;
  }
  return state;
}

export function readSecretState(state) {
  if (state.mode === "env") {
    const env = (state.env || "").trim();
    if (!env && state.optional) return { mode: "unset" };
    return { mode: "env", env };
  }
  const value = state.value || "";
  if (value.trim()) {
    return { mode: "literal", value, configured: false };
  }
  if (state.configured && !state.cleared) {
    return { mode: "literal", value: "", configured: true };
  }
  return state.optional
    ? { mode: "unset" }
    : { mode: "literal", value: "", configured: false };
}

export function renderSecretHtml(state, options) {
  const {
    esc,
    actionAttr = "data-secret-act",
    inputClass = "w-full h-9 px-3 rounded-lg border border-stone-300",
    envInputExtraClass = "font-mono",
    valueInputExtraClass = "",
    envPlaceholder = state.defaultEnv || "环境变量名",
    literalPlaceholder = state.optional ? "未设置" : "输入密钥",
    keptPlaceholder = "已设置（留空保持不变）",
    required = false,
  } = options;
  const kept = state.configured && !state.cleared;
  const reqAttr = required ? " required" : "";
  if (state.mode === "env") {
    const cls = [inputClass, envInputExtraClass].filter(Boolean).join(" ");
    return `
      <input type="text" data-secret-role="env" autocomplete="off" value="${esc(state.env)}" placeholder="${esc(envPlaceholder)}"${reqAttr}
        class="${cls}" />
      <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
        <button type="button" ${actionAttr}="literal" class="underline hover:text-stone-900 cursor-pointer">改为直接填写</button>
        ${state.optional ? `<button type="button" ${actionAttr}="clear" class="underline text-red-600 cursor-pointer">清除</button>` : ""}
      </div>`;
  }
  const ph = kept ? keptPlaceholder : literalPlaceholder;
  const cls = [inputClass, valueInputExtraClass].filter(Boolean).join(" ");
  return `
    <input type="password" data-secret-role="value" value="${esc(state.value)}" placeholder="${esc(ph)}" autocomplete="new-password"${reqAttr}
      class="${cls}" />
    <div class="mt-1.5 flex gap-3 text-xs text-stone-500">
      <button type="button" ${actionAttr}="env" class="underline hover:text-stone-900 cursor-pointer">改用环境变量</button>
      ${kept && state.optional ? `<button type="button" ${actionAttr}="clear" class="underline text-red-600 cursor-pointer">清除</button>` : ""}
    </div>`;
}

export function mountSecretField(host, field, options = {}) {
  const optional = options.optional ?? host.hasAttribute("data-optional");
  const defaultEnv = options.defaultEnv ?? host.dataset.defaultEnv ?? "";
  const state = createSecretState(field, { optional, defaultEnv });
  const renderOpts = { ...options };

  function render() {
    host.innerHTML = renderSecretHtml(state, renderOpts);
    host.querySelectorAll("[data-secret-act]").forEach((btn) => {
      btn.addEventListener("click", () => {
        syncSecretFromDom(state, host);
        applySecretAction(state, btn.dataset.secretAct);
        render();
        options.onChange?.(state);
      });
    });
  }

  render();

  return {
    state,
    read() {
      syncSecretFromDom(state, host);
      return readSecretState(state);
    },
    reset(nextField) {
      Object.assign(
        state,
        createSecretState(nextField, { optional, defaultEnv }),
      );
      render();
    },
  };
}
