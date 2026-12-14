(function () {
  "use strict";
  var copy = document.getElementById("copy");
  if (copy) {
    copy.addEventListener("click", function (event) {
      event.preventDefault();
      var text = copy.getAttribute("data-copy") || "";
      var done = function () {
        var old = copy.textContent;
        copy.textContent = "Zkopírováno";
        setTimeout(function () { copy.textContent = old; }, 1500);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {});
      }
    });
  }

  var box = document.getElementById("status");
  var url = box && box.getAttribute("data-url");
  if (!box || !url) { return; }
  var locked = document.getElementById("locked");

  function hide() { box.hidden = true; }
  function show(open, until, applied) {
    box.hidden = false;
    box.className = open ? "open" : "closed";
    if (open && applied === false) {
      // Paid and seen, but NextDNS does not match yet (the watcher retries).
      box.textContent = "Platba přijata, čeká na NextDNS";
    } else if (open && until) {
      var d = new Date(until);
      var hh = ("0" + d.getHours()).slice(-2), mm = ("0" + d.getMinutes()).slice(-2);
      box.textContent = "Otevřeno do " + hh + ":" + mm;
    } else {
      box.textContent = open ? "Otevřeno" : "Zavřeno";
    }
    if (locked) { locked.hidden = open; }
  }
  function poll() {
    fetch(url, { cache: "no-store" })
      .then(function (r) { if (!r.ok) { throw new Error("status"); } return r.json(); })
      .then(function (s) { show(!!s.open, s.open_until, s.applied); })
      .catch(hide);
  }
  // A page left in a background tab does not poll; it catches up when shown again.
  var timer = null;
  function start() { if (!timer) { poll(); timer = setInterval(poll, 15000); } }
  function stop() { clearInterval(timer); timer = null; }
  document.addEventListener("visibilitychange", function () {
    if (document.hidden) { stop(); } else { start(); }
  });
  start();
})();
