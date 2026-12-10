(function () {
  var box = document.getElementById("status");
  if (!box) return;
  var base = box.getAttribute("data-status-url");
  var slug = box.getAttribute("data-slug");
  if (!base || !slug) { box.hidden = true; return; }
  function tick() {
    fetch(base.replace(/\/+$/, "") + "/api/status/" + encodeURIComponent(slug))
      .then(function (r) { if (!r.ok) throw new Error("status"); return r.json(); })
      .then(function (s) {
        if (s.open && s.open_until) {
          var d = new Date(s.open_until);
          var hh = ("0" + d.getHours()).slice(-2), mm = ("0" + d.getMinutes()).slice(-2);
          box.textContent = "Otevřeno do " + hh + ":" + mm;
        } else {
          box.textContent = "Zavřeno";
        }
        box.hidden = false;
      })
      .catch(function () { box.hidden = true; });
  }
  tick();
  setInterval(tick, 15000);
})();
