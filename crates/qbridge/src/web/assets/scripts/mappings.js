import { Unauthorized } from "./api.js";

export function createMappings({
  $,
  esc,
  api,
  getConfig,
  getStatus,
  toLogin,
  toast,
}) {
  const knownPageSize = 50;
  let knownOffset = 0;
  let knownRequest, boundRequest, searchTimer;

  function renderMappings(mappings) {
    $("map-file").textContent = mappings.mapping_file;
    const bound = [
      ...(mappings.groups || []).map((x) => ({ ...x, kind: "group" })),
      ...(mappings.users || []).map((x) => ({ ...x, kind: "user" })),
    ];
    $("map-bound").innerHTML = bound.length
      ? bound
          .map(
            (x) => `
        <tr>
          <td class="py-2.5 pr-3 text-xs text-stone-600">${x.kind === "group" ? "群" : "用户"}</td>
          <td class="py-2.5 pr-3 font-mono text-xs font-medium">${esc(x.id)}</td>
          <td class="py-2.5 pr-3 font-mono text-xs text-stone-500 break-all">${esc(x.openid)}</td>
          <td class="py-2.5 text-right">
            <button type="button" data-unbind data-kind="${x.kind}" data-openid="${esc(x.openid)}"
              class="text-xs text-red-600 hover:underline cursor-pointer">解绑</button>
          </td>
        </tr>`,
          )
          .join("")
      : '<tr><td colspan="4" class="py-6 text-center text-xs text-stone-400">暂无自定义映射</td></tr>';
  }

  function mappingRowMessage(text) {
    return `<tr><td colspan="4" class="py-6 text-center text-xs text-stone-500">${esc(text)}</td></tr>`;
  }

  function renderKnown(list, emptyMsg) {
    $("map-known").innerHTML = list.length
      ? list
          .map((x) => {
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
          })
          .join("")
      : mappingRowMessage(emptyMsg);
  }

  function mappingsVisible() {
    return (
      !$("view-app").hidden && getConfig() && location.hash === "#mappings"
    );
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
      const mappings = await api("/api/mappings?include_known=false", {
        signal,
      });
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
      const empty =
        getStatus().mode !== "running"
          ? "服务运行后可见"
          : q || offset
            ? "没有匹配的记录"
            : "收到消息后将自动显示见过的 OpenID";
      renderKnown(rows, empty);
      if (rows.length)
        $("map-range").textContent =
          `第 ${offset + 1}–${offset + rows.length} 条`;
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
  $("map-prev").addEventListener("click", () =>
    loadKnown(Math.max(0, knownOffset - knownPageSize)),
  );
  $("map-next").addEventListener("click", () =>
    loadKnown(knownOffset + knownPageSize),
  );

  document
    .querySelector('[data-page="mappings"]')
    .addEventListener("click", async (e) => {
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
            body: JSON.stringify({
              kind: unbind.dataset.kind,
              openid: unbind.dataset.openid,
            }),
          });
          toast("已解除映射");
          await refreshMappings();
        } catch (err) {
          if (err instanceof Unauthorized) return toLogin();
          toast(err.message, true);
        }
      }
    });

  const MAX_I64 = 9223372036854775807n;

  $("map-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const id = $("map-id").value.trim();
    if (!/^\d+$/.test(id) || BigInt(id) < 1n || BigInt(id) > MAX_I64) {
      return toast(
        "目标编号必须为 1 至 9223372036854775807 的正整数",
        true,
      );
    }
    try {
      await api("/api/mappings", {
        method: "POST",
        body: JSON.stringify({
          kind: $("map-kind").value,
          openid: $("map-openid").value.trim(),
          id,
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

  return { refreshMappings, cancelMappingRequests };
}
