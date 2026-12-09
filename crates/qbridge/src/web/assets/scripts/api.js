export class Unauthorized extends Error {}

export function createApi(getToken) {
  async function api(path, opts = {}) {
    const token = getToken();
    const headers = {
      "Content-Type": "application/json",
      ...(opts.headers || {}),
    };
    if (token) headers.Authorization = "Bearer " + token;
    const res = await fetch(path, { ...opts, headers });
    const text = await res.text();
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (_) {}
    if (res.status === 401) throw new Unauthorized();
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
