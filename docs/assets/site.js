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
    var links = document.querySelectorAll(".nav a[href], .nav-mobile__panel a[href]");
    for (var i = 0; i < links.length; i += 1) {
      var href = links[i].getAttribute("href");
      if (href === current) links[i].setAttribute("aria-current", "page");
    }

    // Mobile menu: close on Escape, on an outside click and when the viewport grows.
    // Scrollable code/table/diagram blocks must be reachable with the keyboard.
    var scrollables = document.querySelectorAll(".table-wrap, .diagram, pre");
    for (var j = 0; j < scrollables.length; j += 1) {
      var el = scrollables[j];
      if (el.scrollWidth > el.clientWidth + 1 && !el.hasAttribute("tabindex")) {
        el.setAttribute("tabindex", "0");
        if (!el.hasAttribute("aria-label")) el.setAttribute("aria-label", "可横向滚动的内容");
      }
    }

    var menu = document.querySelector(".nav-mobile");
    if (menu) {
      var closeMenu = function () {
        menu.removeAttribute("open");
      };
      document.addEventListener("keydown", function (event) {
        if (event.key === "Escape" && menu.hasAttribute("open")) closeMenu();
      });
      document.addEventListener("click", function (event) {
        if (menu.hasAttribute("open") && !menu.contains(event.target)) closeMenu();
      });
      var wide = window.matchMedia && window.matchMedia("(min-width: 721px)");
      var onWide = function () {
        if (wide.matches) closeMenu();
      };
      if (wide) {
        if (wide.addEventListener) wide.addEventListener("change", onWide);
        else if (wide.addListener) wide.addListener(onWide);
      }
    }
  });
})();
