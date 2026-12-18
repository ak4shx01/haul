// Apply the last theme before first paint so the window never flashes the wrong colors.
(function () {
  var t = localStorage.getItem("haul-theme") || "system";
  if (t === "system") t = matchMedia("(prefers-color-scheme: light)").matches ? "haul-light" : "haul-dark";
  document.documentElement.dataset.theme = t;
  if (/Mac/.test(navigator.platform)) document.documentElement.classList.add("mac");
  if ((localStorage.getItem("haul-layout") || "classic") === "classic") document.documentElement.classList.add("classic");
})();
