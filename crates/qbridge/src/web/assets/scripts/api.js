export const MAX_I64 = 9223372036854775807n;

export function isPositiveI64(raw) {
  if (typeof raw !== "string" || !/^\d+$/.test(raw)) return false;
  const value = BigInt(raw);
  return value >= 1n && value <= MAX_I64;
}

export function validateNewPassword(password, confirm) {
  const p1 = String(password ?? "").trim();
  const p2 = String(confirm ?? "").trim();
  if (p1.length < 6) return "新密码长度至少为 6 位。";
  if (!/^[\x21-\x7e]+$/.test(p1))
    return "新密码仅支持可见 ASCII 字符（字母、数字和符号，不含空格）。";
  if (p1 !== p2) return "两次输入的密码不一致。";
  return null;
}

export class Unauthorized extends Error {}

export function createApi(getToken, { onUnauthorized } = {}) {
  async function api(path, opts = {}) {
    const {
      unauthorizedMessage = "",
      shouldHandleUnauthorized,
      headers: extraHeaders,
      ...fetchOpts
    } = opts;
    const token = getToken();
    const headers = {
      "Content-Type": "application/json",
      ...(extraHeaders || {}),
    };
    if (token) headers.Authorization = "Bearer " + token;
    const res = await fetch(path, { ...fetchOpts, headers });
    const text = await res.text();
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (_) {}
    if (res.status === 401) {
      const active =
        !fetchOpts.signal?.aborted &&
        (!token || getToken() === token) &&
        (!shouldHandleUnauthorized || shouldHandleUnauthorized());
      if (active && onUnauthorized) {
        onUnauthorized(unauthorizedMessage);
      }
      throw new Unauthorized(unauthorizedMessage);
    }
    if (!res.ok) {
      const error = new Error(
        (data && data.error) || text || "HTTP " + res.status,
      );
      error.saved = data?.saved === true;
      throw error;
    }
    return data;
  }
  return api;
}
