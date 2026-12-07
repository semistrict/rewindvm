(function () {
  "use strict";

  const params = new URLSearchParams(window.location.search);
  let mode = params.get("mode") || "buggy";

  const stage = document.getElementById("doc-stage");
  const layout = document.querySelector(".layout");
  const mainEl = document.querySelector(".main");
  const sidebar = document.querySelector(".sidebar");
  const stickyBar = document.querySelector(".sticky-bar");
  const tables = Array.from(document.querySelectorAll(".table-wrap"));

  // Measure natural document geometry once at scrollY = 0 before any transform.
  const layoutRect0 = layout.getBoundingClientRect();
  const mainRect0 = mainEl.getBoundingClientRect();
  const sidebarRect0 = sidebar.getBoundingClientRect();
  const stickyBarRect0 = stickyBar.getBoundingClientRect();
  const tableRects0 = tables.map((el) => {
    const r = el.getBoundingClientRect();
    return { top: r.top, bottom: r.bottom, height: r.height };
  });

  const sidebarEngageY = sidebarRect0.top;
  const sidebarMaxTravel = Math.max(0, layoutRect0.bottom - sidebarRect0.bottom);

  const mainPadBottom = parseFloat(getComputedStyle(mainEl).paddingBottom) || 0;
  const stickyBarEngageY = stickyBarRect0.top;
  const stickyBarMaxTravel = Math.max(
    0,
    mainRect0.bottom - mainPadBottom - stickyBarRect0.bottom
  );

  function maxScrollY() {
    return Math.max(0, stage.scrollHeight - window.innerHeight);
  }

  function clamp(v, lo, hi) {
    return Math.max(lo, Math.min(hi, v));
  }

  let predY = 0;
  let srvY = 0;
  let targetSrvY = 0;
  let frameSeq = 0;
  let reqSeq = 0;
  let ackedSeq = 0;
  let failedSyncs = 0;
  let lastSyncError = null;
  let inFlight = false;
  let dirtySync = false;
  let capturePaused = false;
  let pendingAck = null;

  function applyCompositor() {
    const maxY = maxScrollY();
    predY = clamp(predY, 0, maxY);
    srvY = clamp(srvY, 0, maxY);

    stage.style.transform = `translate3d(0, ${-Math.round(predY)}px, 0)`;

    if (mode === "fixed") {
      // Piecewise-linear sticky clamping evaluated at optimistic predY.
      const sbDy = clamp(predY - sidebarEngageY, 0, sidebarMaxTravel);
      const barDy = clamp(predY - stickyBarEngageY, 0, stickyBarMaxTravel);
      sidebar.style.transform = `translate3d(0, ${Math.round(sbDy)}px, 0)`;
      stickyBar.style.transform = `translate3d(0, ${Math.round(barDy)}px, 0)`;

      // Nested wide tables inherit ancestor document scroll in lockstep.
      for (const el of tables) {
        el.style.transform = "";
        el.style.clipPath = "";
        el.style.position = "";
        el.style.zIndex = "";
      }
    } else {
      // Bug 1: Sticky elements only check whether the server's stale srvY crossed
      // the engage threshold. Crossing the threshold optimistically lets them scroll
      // off-screen until the server response arrives and snaps them back.
      const sbDy =
        srvY >= sidebarEngageY
          ? clamp(srvY - sidebarEngageY, 0, sidebarMaxTravel)
          : 0;
      const barDy =
        srvY >= stickyBarEngageY
          ? clamp(srvY - stickyBarEngageY, 0, stickyBarMaxTravel)
          : 0;
      sidebar.style.transform = `translate3d(0, ${Math.round(sbDy)}px, 0)`;
      stickyBar.style.transform = `translate3d(0, ${Math.round(barDy)}px, 0)`;

      // Bug 2: Horizontally overflowing tables keep a separate scroll node without
      // ancestor scroll decomposition. During optimistic scroll they lag behind at
      // the stale server offset srvY (colliding with headings/text below) and keep
      // a stale server-space viewport clip rect.
      const lagY = Math.round(predY - srvY);
      const vh = window.innerHeight;
      for (let i = 0; i < tables.length; i++) {
        const el = tables[i];
        const rect0 = tableRects0[i];
        if (Math.abs(lagY) > 0) {
          el.style.position = "relative";
          el.style.zIndex = "5";
          el.style.transform = `translate3d(0, ${lagY}px, 0)`;
          const staleOverflowBottom = Math.max(0, Math.round(rect0.bottom - (srvY + vh)));
          if (staleOverflowBottom > 0 && staleOverflowBottom < rect0.height) {
            el.style.clipPath = `inset(0px 0px ${staleOverflowBottom}px 0px)`;
          } else {
            el.style.clipPath = "";
          }
        } else {
          el.style.transform = "";
          el.style.clipPath = "";
          el.style.position = "";
          el.style.zIndex = "";
        }
      }
    }

    frameSeq += 1;
  }

  function applyServerAck(data) {
    if (data.seq >= ackedSeq) {
      ackedSeq = data.seq;
      srvY = clamp(Number(data.serverScrollY) || 0, 0, maxScrollY());
      if (mode === "buggy" && srvY > predY) {
        // Bug 3 follow-up: after a scroll-chaining stall froze predY over a
        // horizontal table, the server ack snaps predY forward abruptly.
        predY = srvY;
      }
      applyCompositor();
    }
  }

  async function flushScrollSync() {
    if (inFlight || !dirtySync) {
      return;
    }
    inFlight = true;
    dirtySync = false;
    reqSeq += 1;
    const seq = reqSeq;
    const desiredY = targetSrvY;
    try {
      const resp = await fetch("/api/scroll", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ seq, scrollY: desiredY }),
      });
      if (!resp.ok) {
        failedSyncs += 1;
        lastSyncError = `HTTP ${resp.status}`;
      } else {
        const data = await resp.json();
        if (capturePaused) {
          if (!pendingAck || data.seq >= pendingAck.seq) {
            pendingAck = data;
          }
        } else {
          applyServerAck(data);
        }
      }
    } catch (err) {
      failedSyncs += 1;
      lastSyncError = String(err);
    } finally {
      inFlight = false;
      if (dirtySync) {
        flushScrollSync();
      }
    }
  }

  window.addEventListener(
    "wheel",
    (ev) => {
      ev.preventDefault();
      const dy = ev.deltaY;
      if (!dy) {
        return;
      }

      const maxY = maxScrollY();
      targetSrvY = clamp(targetSrvY + dy, 0, maxY);

      if (mode === "buggy") {
        // Bug 3: Hit-testing a wheel event over a horizontally-overflowing table
        // selects the table's scroll container (max_y == 0) and stalls local
        // vertical prediction until the server catches up.
        const hitEl = document.elementFromPoint(ev.clientX, ev.clientY);
        const overTable = hitEl && hitEl.closest(".table-wrap");
        if (!overTable) {
          predY = clamp(predY + dy, 0, maxY);
        }
      } else {
        // Fixed: vertical wheel deltas chain cleanly past horizontal-only tables.
        predY = clamp(predY + dy, 0, maxY);
      }

      applyCompositor();
      dirtySync = true;
      flushScrollSync();
    },
    { passive: false }
  );

  function snapshotState() {
    return {
      mode,
      predX: 0,
      predY: Math.round(predY),
      srvX: 0,
      srvY: Math.round(srvY),
      targetSrvY: Math.round(targetSrvY),
      maxScrollY: Math.round(maxScrollY()),
      frameSeq,
      reqSeq,
      ackedSeq,
      failedSyncs,
      lastSyncError,
      layerCount: 3 + tables.length,
      inFlight,
      dirtySync,
    };
  }

  window.__scrollClient = {
    waitReady() {
      return document.fonts.ready.then(() => this.waitPaint());
    },
    setMode(nextMode) {
      mode = nextMode;
      predY = 0;
      srvY = 0;
      targetSrvY = 0;
      frameSeq = 0;
      reqSeq = 0;
      ackedSeq = 0;
      failedSyncs = 0;
      lastSyncError = null;
      dirtySync = false;
      capturePaused = false;
      pendingAck = null;
      applyCompositor();
    },
    getState() {
      return snapshotState();
    },
    beginCapture() {
      capturePaused = true;
      return new Promise((resolve) => {
        requestAnimationFrame(() => resolve(snapshotState()));
      });
    },
    endCapture() {
      capturePaused = false;
      if (pendingAck !== null) {
        const ack = pendingAck;
        pendingAck = null;
        applyServerAck(ack);
      }
      return snapshotState();
    },
    waitPaint() {
      return new Promise((resolve) => {
        requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)));
      });
    },
    waitSyncSettled(timeoutMs) {
      const deadline = performance.now() + (timeoutMs || 5000);
      return new Promise((resolve) => {
        function check() {
          if (!inFlight && !dirtySync) {
            resolve(snapshotState());
            return;
          }
          if (performance.now() >= deadline) {
            resolve(snapshotState());
            return;
          }
          setTimeout(check, 20);
        }
        check();
      });
    },
  };

  applyCompositor();
})();
