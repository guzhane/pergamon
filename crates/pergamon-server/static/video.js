(function () {
  var video = document.getElementById("pergamon-video");
  var cues = Array.prototype.slice.call(document.querySelectorAll("a.vtt-cue"));
  if (!video || !cues.length) return;
  cues.forEach(function (a) {
    a.addEventListener("click", function (e) {
      var start = parseFloat(a.getAttribute("data-start"));
      if (!isNaN(start)) {
        e.preventDefault();
        video.currentTime = start;
        var p = video.play();
        if (p && p.catch) p.catch(function () {});
      }
    });
  });
  video.addEventListener("timeupdate", function () {
    var t = video.currentTime, active = null;
    for (var i = 0; i < cues.length; i++) {
      var s = parseFloat(cues[i].getAttribute("data-start"));
      var end = parseFloat(cues[i].getAttribute("data-end"));
      if (!isNaN(s) && t >= s && (isNaN(end) || end <= s || t < end)) active = cues[i];
    }
    cues.forEach(function (a) {
      var on = a === active;
      a.classList.toggle("is-active", on);
      if (a.parentElement) a.parentElement.classList.toggle("is-active", on);
    });
  });
})();
