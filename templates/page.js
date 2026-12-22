// Small helpers for every page of an archive, loaded once and then kept by the browser
// (the link carries a version, so a changed file gets a new address).
(function () {
  // "Jump to page" on long threads and boards (hidden without JavaScript).
  document.querySelectorAll('.pager-jump').forEach(function (f) {
    f.hidden = false;
    f.addEventListener('submit', function (e) {
      e.preventDefault();
      var n = parseInt(f.querySelector('input').value, 10), total = parseInt(f.dataset.total, 10);
      if (!(n >= 1)) return;
      n = Math.min(n, total);
      location.href = n === 1 ? f.dataset.first : f.dataset.pattern.replace('{n}', n);
    });
  });

  // Images come from the Wayback Machine and often take 5-20 s. Until one arrives it shows a
  // "loading" box (CSS); one that was never saved becomes a short note with a Wayback link.
  function ok(img) { img.classList.add('img-ok'); }
  function missing(img) {
    var src = img.getAttribute('src') || '';
    var orig = src.replace(/^https:\/\/web\.archive\.org\/web\/[0-9]*im_\//, '');
    var a = document.createElement('a');
    a.className = 'img-missing'; a.rel = 'nofollow';
    a.href = orig === src ? src : 'https://web.archive.org/web/2/' + orig;
    var alt = (img.alt || '').replace(/[\u200b\[\]]/g, '').trim();
    a.textContent = 'Image not preserved' + (alt && alt.length < 80 && !/^(image|img|photo|picture|attach(ed)? ?image|attachment)$/i.test(alt) ? ': ' + alt : '');
    img.replaceWith(a);
  }
  document.querySelectorAll('.post-body img').forEach(function (img) {
    if (img.complete) { if (img.naturalWidth) ok(img); else if (img.getAttribute('src')) missing(img); return; }
    img.addEventListener('load', function () { ok(img); }, { once: true });
    img.addEventListener('error', function () { missing(img); }, { once: true });
  });

  // Start fetching a page of this archive when the visitor presses its link, not only when
  // they let go: ~0.1 s sooner. "conservative" = only on a press, so the server never sends
  // pages nobody asked for. Browsers without support do nothing extra.
  if (window.HTMLScriptElement && HTMLScriptElement.supports && HTMLScriptElement.supports('speculationrules')) {
    var base = document.querySelector('.site-name').getAttribute('href');
    var s = document.createElement('script');
    s.type = 'speculationrules';
    s.textContent = JSON.stringify({ prefetch: [{ where: { and: [{ href_matches: base + '*' },
      { not: { href_matches: base + 'search/*' } }, { not: { selector_matches: '[href^="#"]' } }] }, eagerness: 'conservative' }] });
    document.head.appendChild(s);
  }
})();
