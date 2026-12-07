(function () {
  "use strict";

  window.__scrollRef = {
    waitReady() {
      return document.fonts.ready.then(
        () =>
          new Promise((resolve) => {
            requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)));
          })
      );
    },
    maxScrollY() {
      const stage = document.getElementById("doc-stage");
      const height = stage ? stage.scrollHeight : document.documentElement.scrollHeight;
      return Math.max(0, Math.round(height - window.innerHeight));
    },
    scrollToOffset(ox, oy) {
      return new Promise((resolve) => {
        window.scrollTo({ left: ox, top: oy, behavior: "instant" });
        requestAnimationFrame(() =>
          requestAnimationFrame(() => resolve([window.scrollX, window.scrollY]))
        );
      });
    },
  };
})();
