/* CrossFile static site — theme toggle + current-page marker.
   Loaded synchronously in <head> so the saved theme is applied before paint. */
(function () {
  var KEY = "crossfile.site.theme";
  var root = document.documentElement;
  var media =
    window.matchMedia && window.matchMedia("(prefers-color-scheme: light)");

  function systemTheme() {
    return media && media.matches ? "light" : "dark";
  }

  function storedTheme() {
    try {
      return localStorage.getItem(KEY);
    } catch (error) {
      return null;
    }
  }

  function apply(theme, persist) {
    root.setAttribute("data-theme", theme);
    if (persist) {
      try {
        localStorage.setItem(KEY, theme);
      } catch (error) {
        /* private mode: the choice lasts for this page only */
      }
    }
    var button = document.querySelector("[data-theme-toggle]");
    if (button) {
      button.setAttribute("aria-pressed", theme === "light" ? "true" : "false");
      button.setAttribute(
        "aria-label",
        theme === "light" ? "切换到深色主题" : "切换到浅色主题",
      );
    }
  }

  apply(storedTheme() || systemTheme(), false);

  if (media) {
    var onChange = function () {
      if (!storedTheme()) apply(systemTheme(), false);
    };
    if (media.addEventListener) media.addEventListener("change", onChange);
    else if (media.addListener) media.addListener(onChange);
  }

  document.addEventListener("DOMContentLoaded", function () {
    apply(root.getAttribute("data-theme") || systemTheme(), false);

    var button = document.querySelector("[data-theme-toggle]");
    if (button) {
      button.addEventListener("click", function () {
        var next = root.getAttribute("data-theme") === "light" ? "dark" : "light";
        apply(next, true);
      });
    }

    var current = location.pathname.split("/").pop() || "index.html";
    var links = document.querySelectorAll(".nav a[href]");
    for (var i = 0; i < links.length; i += 1) {
      var href = links[i].getAttribute("href");
      if (href === current) links[i].setAttribute("aria-current", "page");
    }
  });
})();
