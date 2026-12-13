// Set-of-Mark DOM extractor.
// Runs as a single expression via Runtime.evaluate and returns a JSON string:
//   { url, title, scrollY, docH, viewportH, dialogOpen, count, elements: [...] }
// Every listed element gets a stable-for-this-snapshot attribute `data-ba-id`
// so actions can address it without repeating the (expensive) selector search.
//
// Selection is priority-ranked before the cap is applied: a modal/dialog with
// 60 calendar cells must not push its own "Search"/"Done" button out of the
// list (a real failure seen on Google Flights).
(() => {
  const MAX_ELEMENTS = 180;
  const MAX_CANDIDATES = 900;
  const MAX_TEXT = 80;
  const MAX_VALUE = 60;

  document.querySelectorAll('[data-ba-id]').forEach((el) => el.removeAttribute('data-ba-id'));

  const vw = window.innerWidth || 0;
  const vh = window.innerHeight || 0;
  const selector = [
    'a',
    'button',
    'input',
    'textarea',
    'select',
    'summary',
    '[role="button"]',
    '[role="link"]',
    '[role="checkbox"]',
    '[role="radio"]',
    '[role="tab"]',
    '[role="menuitem"]',
    '[role="option"]',
    '[role="searchbox"]',
    '[role="combobox"]',
    '[role="switch"]',
    '[role="textbox"]',
    '[onclick]',
    '[contenteditable="true"]',
    '[tabindex]:not([tabindex="-1"])',
  ].join(',');

  const clean = (s) =>
    String(s == null ? '' : s)
      .replace(/\s+/g, ' ')
      .trim();

  const clip = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);

  const visible = (el) => {
    if (!el.getClientRects().length) return false;
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden') return false;
    if (parseFloat(cs.opacity || '1') === 0) return false;
    if (el.closest('[aria-hidden="true"]')) return false;
    if (el.closest('[inert]')) return false;
    const r = el.getBoundingClientRect();
    return r.width > 1 && r.height > 1;
  };

  const DIALOG_SELECTOR = 'dialog,[role="dialog"],[aria-modal="true"]';
  const dialog = document.querySelector(DIALOG_SELECTOR);
  const dialogOpen = !!(dialog && visible(dialog));

  const kindWeight = (tag, type, role) => {
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return 3;
    if (tag === 'button') return 3;
    if (role === 'button' || role === 'link') return 2;
    if (tag === 'a') return 1;
    return 1;
  };

  const candidates = [];
  let order = 0;
  for (const el of document.querySelectorAll(selector)) {
    if (candidates.length >= MAX_CANDIDATES) break;
    if (el === document.body || el === document.documentElement) continue;
    if (!visible(el)) continue;
    const rect = el.getBoundingClientRect();
    const onscreen = rect.bottom > 0 && rect.top < vh && rect.right > 0 && rect.left < vw;
    const inDialog = !!(el.closest(DIALOG_SELECTOR) && dialogOpen);
    candidates.push({
      el,
      rect,
      onscreen,
      inDialog,
      order: order++,
      weight: kindWeight(el.tagName.toLowerCase(), (el.type || '').toLowerCase(), el.getAttribute('role')),
    });
  }

  // Priority: dialog contents first, then on-screen, then by interactive weight.
  const ranked = candidates
    .slice()
    .sort((a, b) => {
      if (a.inDialog !== b.inDialog) return a.inDialog ? -1 : 1;
      if (a.onscreen !== b.onscreen) return a.onscreen ? -1 : 1;
      if (a.weight !== b.weight) return b.weight - a.weight;
      return a.order - b.order;
    })
    .slice(0, MAX_ELEMENTS)
    .sort((a, b) => a.order - b.order);

  const elements = ranked.map((cand, index) => {
    const { el, rect, inDialog, onscreen } = cand;
    const tag = el.tagName.toLowerCase();
    const id = index + 1;

    let label = '';
    if (tag === 'input' || tag === 'textarea') {
      label = el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.value || '';
    } else {
      label =
        el.innerText ||
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.getAttribute('alt') ||
        '';
    }

    const item = {
      id,
      tag,
      type: (el.type || el.getAttribute('type') || '').toString(),
      text: clip(clean(label), MAX_TEXT),
      placeholder: clip(clean(el.getAttribute('placeholder') || ''), MAX_TEXT),
      x: Math.round((rect.left + rect.width / 2) * 10) / 10,
      y: Math.round((rect.top + rect.height / 2) * 10) / 10,
      onscreen,
      inDialog,
      w: Math.round(rect.width),
      h: Math.round(rect.height),
    };

    if (tag === 'input' || tag === 'textarea') {
      item.value = clip(clean(el.value || ''), MAX_VALUE);
    }
    if (el.type === 'checkbox' || el.type === 'radio' || el.getAttribute('role') === 'switch') {
      item.checked = !!el.checked;
    }
    if (tag === 'select') {
      item.options = Array.from(el.options || [])
        .slice(0, 12)
        .map((o) => clip(clean(o.text || o.value), 40));
    }
    return item;
  });

  // ids must match the DOM marks, so assign them in the final order
  ranked.forEach((cand, index) => {
    cand.el.setAttribute('data-ba-id', String(index + 1));
  });

  return JSON.stringify({
    url: location.href,
    title: document.title,
    scrollY: Math.round(window.scrollY || 0),
    docH: Math.max(
      document.body ? document.body.scrollHeight : 0,
      document.documentElement ? document.documentElement.scrollHeight : 0
    ),
    viewportH: vh,
    dialogOpen,
    count: elements.length,
    elements,
  });
})()
