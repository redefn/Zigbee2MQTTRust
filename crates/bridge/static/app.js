// Live updates: the server sends HTML fragments over Server-Sent Events; each
// top-level element replaces the element with the same id. A control the user
// is moving right now is left alone, so a slider does not jump under the finger.
(() => {
  let lastInput = 0;
  const sheet = () => document.getElementById("sheet");

  document.addEventListener("input", (e) => {
    lastInput = Date.now();
    const out = e.target.dataset.pct && document.getElementById(e.target.dataset.pct);
    if (out) out.textContent = Math.round((e.target.value * 100) / 254) + "%";
  });
  document.addEventListener("click", (e) => {
    if (e.target.closest("[data-close]")) sheet().innerHTML = "";
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") sheet().innerHTML = "";
  });

  const swap = (html) => {
    const t = document.createElement("template");
    t.innerHTML = html;
    for (const el of [...t.content.children]) {
      const old = el.id && document.getElementById(el.id);
      if (!old) continue;
      if (old.contains(document.activeElement) && Date.now() - lastInput < 2000) continue;
      old.replaceWith(el);
      htmx.process(el);
    }
  };

  // /#<ieee>/<channel> opens that channel's panel: a bookmark for one lamp.
  const open = location.hash.slice(1).split("/");
  if (open.length === 2) {
    document.addEventListener("DOMContentLoaded", () =>
      htmx.ajax("GET", `/sheet/${encodeURIComponent(open[0])}/${encodeURIComponent(open[1])}`, "#sheet"),
    );
  }

  let lost = false;
  const events = new EventSource("/events?page=" + encodeURIComponent(location.pathname));
  events.addEventListener("update", (e) => swap(e.data));
  events.addEventListener("reload", () => location.reload());
  events.onerror = () => {
    lost = true;
    document.body.classList.add("offline");
  };
  // After a lost connection the page may have missed changes: start over.
  events.onopen = () => {
    if (lost) location.reload();
  };
})();
