import { Unauthorized } from "./api.js";

export function createLogs({ $, api, getConfig, toast }) {
  let refreshingLogs = false;
  let loadedLogs = false;

  function logsVisible() {
    return (
      location.hash === "#logs" && !document.hidden && !$("view-app").hidden
    );
  }

  function renderLogLines(log, lines) {
    const content = document.createDocumentFragment();
    for (const [index, line] of lines.entries()) {
      if (index > 0) content.append("\n");
      const prefix =
        /^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} +)(ERROR|WARN|INFO|DEBUG|TRACE)(?= )/.exec(
          line,
        );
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
    const session = getConfig();
    const isCurrent = () => getConfig() === session && logsVisible();
    try {
      const data = await api("/api/logs", {
        cache: "no-store",
        unauthorizedMessage: "密码已失效，请重新登录。",
        shouldHandleUnauthorized: isCurrent,
      });
      if (!isCurrent()) return;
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
      if (!isCurrent() || err instanceof Unauthorized) return;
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
      await api("/api/logs/level", {
        method: "PUT",
        body: JSON.stringify({ level }),
        unauthorizedMessage: "密码已失效，请重新登录。",
      });
      toast("日志级别已生效");
      await refreshLogs();
    } catch (err) {
      if (err instanceof Unauthorized) return;
      toast(err.message, true);
    } finally {
      button.disabled = !loadedLogs;
    }
  });

  function resetLogs() {
    loadedLogs = false;
    $("log-level-save").disabled = true;
  }

  return { refreshLogs, resetLogs };
}
