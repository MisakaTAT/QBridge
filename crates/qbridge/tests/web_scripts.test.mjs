import assert from "node:assert/strict";
import test from "node:test";
import {
  createApi,
  isPositiveI64,
  MAX_I64,
  Unauthorized,
  validateNewPassword,
} from "../src/web/assets/scripts/api.js";
import {
  applySecretAction,
  createSecretState,
  mountSecretField,
  readSecretState,
  renderSecretHtml,
  syncSecretFromDom,
} from "../src/web/assets/scripts/secret.js";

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

test("isPositiveI64 checks inclusive [1, MAX_I64] decimal strings", () => {
  assert.equal(isPositiveI64("1"), true);
  assert.equal(isPositiveI64(MAX_I64.toString()), true);
  assert.equal(isPositiveI64("0"), false);
  assert.equal(isPositiveI64((MAX_I64 + 1n).toString()), false);
  assert.equal(isPositiveI64("-1"), false);
  assert.equal(isPositiveI64(" 123 "), false);
  assert.equal(isPositiveI64("12a"), false);
  assert.equal(isPositiveI64(""), false);
  assert.equal(isPositiveI64(123), false);
});

test("validateNewPassword enforces trimmed minimum length, visible ASCII, and confirmation", () => {
  assert.equal(validateNewPassword("12345", "12345"), "新密码长度至少为 6 位。");
  assert.equal(
    validateNewPassword("   123   ", "   123   "),
    "新密码长度至少为 6 位。",
  );
  assert.equal(
    validateNewPassword("我的管理密码", "我的管理密码"),
    "新密码仅支持可见 ASCII 字符（字母、数字和符号，不含空格）。",
  );
  assert.equal(
    validateNewPassword("abc def", "abc def"),
    "新密码仅支持可见 ASCII 字符（字母、数字和符号，不含空格）。",
  );
  assert.equal(validateNewPassword("abcdef", "abcdeg"), "两次输入的密码不一致。");
  assert.equal(validateNewPassword("  Abc123!@#  ", "Abc123!@#"), null);
});

test("createApi invokes onUnauthorized with message and filters stale or aborted requests", async () => {
  const originalFetch = globalThis.fetch;
  try {
    let token = "tok-1";
    const calls = [];
    const api = createApi(() => token, {
      onUnauthorized(msg) {
        calls.push(msg);
        token = "";
      },
    });

    // Normal 401 triggers onUnauthorized once with custom message.
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
    await assert.rejects(
      api("/api/config", { unauthorizedMessage: "密码已失效，请重新登录。" }),
      Unauthorized,
    );
    assert.deepEqual(calls, ["密码已失效，请重新登录。"]);

    // Aborted signal suppresses onUnauthorized.
    token = "tok-2";
    const controller = new AbortController();
    globalThis.fetch = async () => {
      controller.abort();
      return new Response("", { status: 401 });
    };
    await assert.rejects(
      api("/api/mappings", {
        signal: controller.signal,
        unauthorizedMessage: "should-not-fire",
      }),
      Unauthorized,
    );
    assert.equal(calls.length, 1);
    assert.equal(token, "tok-2");

    // Stale request predicate suppresses onUnauthorized.
    globalThis.fetch = async () => new Response("", { status: 401 });
    await assert.rejects(
      api("/api/logs", {
        shouldHandleUnauthorized: () => false,
        unauthorizedMessage: "should-not-fire",
      }),
      Unauthorized,
    );
    assert.equal(calls.length, 1);

    // Parallel 401s deduplicate once the first onUnauthorized clears the session token.
    let resolvers = [];
    globalThis.fetch = () =>
      new Promise((resolve) => {
        resolvers.push(() => resolve(new Response("", { status: 401 })));
      });
    const p1 = api("/api/status", { unauthorizedMessage: "管理密码无效，请重新登录。" });
    const p2 = api("/api/config", { unauthorizedMessage: "管理密码无效，请重新登录。" });
    resolvers[0]();
    await assert.rejects(p1, Unauthorized);
    resolvers[1]();
    await assert.rejects(p2, Unauthorized);
    assert.deepEqual(calls, [
      "密码已失效，请重新登录。",
      "管理密码无效，请重新登录。",
    ]);

    // Non-401 error preserves saved flag and does not call onUnauthorized.
    token = "tok-3";
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ error: "reload failed", saved: true }), {
        status: 500,
      });
    await assert.rejects(api("/api/config"), (err) => {
      assert.equal(err instanceof Unauthorized, false);
      assert.equal(err.message, "reload failed");
      assert.equal(err.saved, true);
      return true;
    });
    assert.equal(calls.length, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("SecretField unifies optional and required state transitions across env, literal, and clear", () => {
  // Optional configured secret: literal -> env -> literal preserves configured.
  const opt = createSecretState(
    { mode: "literal", configured: true },
    { optional: true, defaultEnv: "QBRIDGE_TOKEN" },
  );
  assert.deepEqual(readSecretState(opt), {
    mode: "literal",
    value: "",
    configured: true,
  });

  applySecretAction(opt, "env");
  assert.equal(opt.mode, "env");
  assert.equal(opt.env, "QBRIDGE_TOKEN");
  assert.deepEqual(readSecretState(opt), {
    mode: "env",
    env: "QBRIDGE_TOKEN",
  });
  const envHtml = renderSecretHtml(opt, { esc });
  assert.match(envHtml, /data-secret-act="literal"/);
  assert.match(envHtml, /data-secret-act="clear"/);

  // Back to literal still keeps configured secret.
  applySecretAction(opt, "literal");
  assert.deepEqual(readSecretState(opt), {
    mode: "literal",
    value: "",
    configured: true,
  });

  // Clearing from env resets to literal + cleared -> unset.
  applySecretAction(opt, "env");
  applySecretAction(opt, "clear");
  assert.equal(opt.mode, "literal");
  assert.equal(opt.cleared, true);
  assert.equal(opt.env, "");
  assert.deepEqual(readSecretState(opt), { mode: "unset" });

  // Empty env input on optional field serializes to unset.
  applySecretAction(opt, "env");
  opt.env = "   ";
  assert.deepEqual(readSecretState(opt), { mode: "unset" });

  // Required secret never renders clear and ignores clear action.
  const req = createSecretState(
    { mode: "env", env: "QBRIDGE_QQ_SECRET" },
    { optional: false, defaultEnv: "QBRIDGE_QQ_SECRET" },
  );
  const reqEnvHtml = renderSecretHtml(req, { esc, required: true });
  assert.doesNotMatch(reqEnvHtml, /data-secret-act="clear"/);
  assert.match(reqEnvHtml, / required/);
  applySecretAction(req, "clear");
  assert.equal(req.mode, "env");
  req.env = "  ";
  assert.deepEqual(readSecretState(req), { mode: "env", env: "" });
});

test("mountSecretField synchronizes DOM input before switching modes and on read/reset", () => {
  const buttons = [];
  let input = { value: "" };
  let html = "";
  const host = {
    dataset: { defaultEnv: "QBRIDGE_QQ_SECRET" },
    hasAttribute: () => false,
    set innerHTML(next) {
      html = next;
      buttons.length = 0;
      const matches = [...next.matchAll(/data-secret-act="([^"]+)"/g)];
      for (const m of matches) {
        const listeners = [];
        buttons.push({
          dataset: { secretAct: m[1] },
          addEventListener: (_type, fn) => listeners.push(fn),
          click: () => listeners.forEach((fn) => fn()),
        });
      }
      const valueMatch = next.match(/value="([^"]*)"/);
      input = { value: valueMatch ? valueMatch[1] : "" };
    },
    get innerHTML() {
      return html;
    },
    querySelector(selector) {
      if (
        (selector === '[data-secret-role="env"]' &&
          html.includes('data-secret-role="env"')) ||
        (selector === '[data-secret-role="value"]' &&
          html.includes('data-secret-role="value"'))
      ) {
        return input;
      }
      return null;
    },
    querySelectorAll: () => buttons,
  };

  let changes = 0;
  const field = mountSecretField(host, null, {
    esc,
    onChange: () => {
      changes += 1;
    },
  });
  input.value = "my-secret";
  assert.deepEqual(field.read(), {
    mode: "literal",
    value: "my-secret",
    configured: false,
  });

  // Switch to env mode -> fills defaultEnv, preserves typed literal on round-trip.
  buttons[0].click();
  assert.equal(changes, 1);
  assert.deepEqual(field.read(), { mode: "env", env: "QBRIDGE_QQ_SECRET" });
  input.value = "CUSTOM_SECRET_ENV";
  buttons[0].click();
  assert.equal(changes, 2);
  assert.deepEqual(field.read(), {
    mode: "literal",
    value: "my-secret",
    configured: false,
  });

  // Switching back to env remembers CUSTOM_SECRET_ENV.
  buttons[0].click();
  assert.deepEqual(field.read(), { mode: "env", env: "CUSTOM_SECRET_ENV" });

  // Sync helper directly handles DOM extraction.
  input.value = "SYNCED_ENV";
  syncSecretFromDom(field.state, host);
  assert.equal(field.state.env, "SYNCED_ENV");

  // Reset replaces state cleanly.
  field.reset({ mode: "literal", configured: true });
  assert.deepEqual(field.read(), {
    mode: "literal",
    value: "",
    configured: true,
  });
});
