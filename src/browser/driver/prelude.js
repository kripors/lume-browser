// Lume PageDriver prelude (TOOL-01). Installed at document-start via wry
// with_initialization_script and re-ensured host-side on every dispatch.
// No eval / new Function (strict-CSP pages block those; host evaluation
// is not page script). Exposes window.__lume_page_driver.snapshot()
// returning {ok:true,value} | {ok:false,error}; never throws.
(() => {
  if (window.__lume_page_driver) return;
  // attachShadow recorder (Q2): records every host incl. mode:"closed".
  const shadowHosts = [];
  try {
    const orig = Element.prototype.attachShadow;
    if (orig && !Element.prototype.__lume_shadow_wrapped) {
      Element.prototype.__lume_shadow_wrapped = true;
      Element.prototype.attachShadow = function (init) {
        const root = orig.call(this, init);
        // WeakRef only: never retain hosts (removed ones must be
        // collectable); snapshot re-checks isConnected before reporting.
        try { shadowHosts.push({ ref: new WeakRef(this), mode: init && init.mode }); } catch (e) {}
        return root;
      };
    }
  } catch (e) {}
  window.__lume_shadow_hosts = shadowHosts;

  const CAP = 500;
  const LANDMARKS = { NAV: 'navigation', MAIN: 'main', HEADER: 'banner', FOOTER: 'contentinfo', ASIDE: 'complementary', FORM: 'form', SECTION: 'region' };
  const INPUT_ROLES = { text: 'textbox', search: 'searchbox', email: 'textbox', tel: 'textbox', url: 'textbox', password: 'textbox', number: 'spinbutton', range: 'slider', checkbox: 'checkbox', radio: 'radio', button: 'button', submit: 'button', reset: 'button', image: 'button' };

  function rectOf(el) {
    try { const r = el.getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height }; }
    catch (e) { return { x: 0, y: 0, width: 0, height: 0 }; }
  }
  function clean(s) { return String(s == null ? '' : s).replace(/\s+/g, ' ').trim().slice(0, 120); }
  function hostDesc(el) {
    let d = (el.tagName || 'unknown').toLowerCase();
    if (el.id) d += '#' + el.id;
    return d;
  }
  function textOf(el) {
    try { return clean(el.innerText || el.textContent || ''); } catch (e) { return ''; }
  }
  function nameFor(el, role) {
    const aria = clean(el.getAttribute && el.getAttribute('aria-label'));
    if (aria) return aria;
    const lb = el.getAttribute && el.getAttribute('aria-labelledby');
    if (lb) {
      const doc = el.ownerDocument;
      const parts = lb.split(/\s+/).map(id => { const t = doc && doc.getElementById(id); return t ? textOf(t) : ''; }).filter(Boolean);
      if (parts.length) return clean(parts.join(' '));
    }
    if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT') {
      const doc = el.ownerDocument;
      if (el.id && doc) { const l = doc.querySelector('label[for="' + CSS.escape(el.id) + '"]'); if (l) return textOf(l); }
      const wrap = el.closest && el.closest('label');
      if (wrap) return textOf(wrap);
    }
    const alt = clean(el.getAttribute && el.getAttribute('alt'));
    if (alt) return alt;
    if (el.tagName === 'INPUT' && (el.type === 'submit' || el.type === 'button' || el.type === 'reset')) {
      const v = clean(el.value);
      if (v) return v;
    }
    const own = textOf(el);
    if (own && role !== 'textbox' && role !== 'searchbox' && role !== 'spinbutton' && role !== 'slider' && role !== 'listbox' && role !== 'combobox') return own;
    if ((el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') && el.placeholder) return clean(el.placeholder);
    const title = clean(el.getAttribute && el.getAttribute('title'));
    if (title) return title;
    return own;
  }
  function roleFor(el) {
    const explicit = el.getAttribute && clean(el.getAttribute('role'));
    if (explicit) return explicit.split(' ')[0];
    // Only the editing host is a textbox; isContentEditable is inherited
    // by every descendant, which keeps its normal role (or none).
    if (el.isContentEditable) {
      const host = el.closest ? el.closest('[contenteditable]:not([contenteditable="false"])') : null;
      if (host === el) return 'textbox';
      if (!host && el.ownerDocument && el.ownerDocument.designMode === 'on' && el.ownerDocument.body === el) return 'textbox';
    }
    const tag = el.tagName;
    if (tag === 'A') return el.hasAttribute('href') ? 'link' : null;
    if (tag === 'BUTTON') return 'button';
    if (tag === 'INPUT') return INPUT_ROLES[(el.type || 'text').toLowerCase()] || 'textbox';
    if (tag === 'SELECT') return 'listbox';
    if (tag === 'TEXTAREA') return 'textbox';
    if (/^H[1-6]$/.test(tag)) return 'heading';
    if (LANDMARKS[tag]) {
      if (tag === 'SECTION' && !clean(el.getAttribute('aria-label')) && !el.getAttribute('aria-labelledby')) return null;
      return LANDMARKS[tag];
    }
    if (el.hasAttribute && el.hasAttribute('tabindex') && el.getAttribute('tabindex') === '0') return 'generic';
    return null;
  }
  function isVisible(el, view) {
    try {
      if (!el.getClientRects || el.getClientRects().length === 0) return false;
      const cs = view.getComputedStyle(el);
      return cs.display !== 'none' && cs.visibility !== 'hidden';
    } catch (e) { return false; }
  }
  function inViewport(el, view) {
    const r = rectOf(el);
    return r.x + r.width > 0 && r.y + r.height > 0 && r.x < view.innerWidth && r.y < view.innerHeight;
  }
  function nodeValue(el) {
    const tag = el.tagName;
    if (tag === 'INPUT' && (el.type || '').toLowerCase() === 'password') return null;
    if (tag === 'SELECT') { try { return el.value != null ? String(el.value) : null; } catch (e) { return null; } }
    if (tag === 'INPUT' || tag === 'TEXTAREA') { try { return el.value != null ? String(el.value) : null; } catch (e) { return null; } }
    return null;
  }

  function fail(error) { return { ok: false, error }; }
  function resolve(ref) {
    const refs = window.__lume_refs;
    const el = refs && refs.get(ref);
    if (!el || !el.isConnected) return null;
    return el;
  }
  function highlight(el) {
    // D-13: own shadow root, pointer-events none, ~600 ms, no ref label.
    // Built with createElement + CSSOM only: no <style> element, no
    // innerHTML, no cssText attribute value a strict style-src CSP or
    // Trusted Types policy could block.
    try {
      const doc = el.ownerDocument;
      const r = el.getBoundingClientRect();
      const host = doc.createElement('div');
      host.setAttribute('data-lume-highlight', '');
      const hs = host.style;
      hs.position = 'fixed';
      hs.left = r.x + 'px'; hs.top = r.y + 'px';
      hs.width = r.width + 'px'; hs.height = r.height + 'px';
      hs.pointerEvents = 'none';
      hs.zIndex = '2147483647';
      hs.margin = '0'; hs.padding = '0';
      const sr = host.attachShadow({ mode: 'open' });
      const box = doc.createElement('div');
      const bs = box.style;
      bs.width = '100%'; bs.height = '100%'; bs.boxSizing = 'border-box';
      bs.outline = '2px solid #4da3ff'; bs.outlineOffset = '2px';
      sr.appendChild(box);
      (doc.body || doc.documentElement).appendChild(host);
      setTimeout(() => { try { host.remove(); } catch (e) {} }, 600);
    } catch (e) {}
  }
  // Observable state of a form-ish target for D-06 value evidence:
  // checkbox/radio track checked, text controls their value, anything
  // else (contenteditable, click targets) their textContent.
  function valueOf(el) {
    try {
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) return String(!!el.checked);
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return String(el.value != null ? el.value : '');
      return el.textContent || '';
    } catch (e) { return ''; }
  }
  // Every root from the target up to the top document (shadow roots,
  // documents): mutations do not cross shadow boundaries, so one
  // observer must watch each root on the chain.
  function evidenceRoots(el) {
    const targets = [];
    let node = el;
    const seen = new Set();
    while (node && !seen.has(node)) {
      seen.add(node);
      let root = null;
      try { root = node.getRootNode ? node.getRootNode() : null; } catch (e) {}
      if (root && root.nodeType === 11) {
        targets.push(root);
        node = root.host;
      } else {
        const d = (root && root.nodeType === 9) ? root : node.ownerDocument;
        if (d && d.documentElement) targets.push(d.documentElement);
        let fv = null;
        try { fv = d && d.defaultView ? d.defaultView.frameElement : null; } catch (e) {}
        if (fv) { node = fv; } else { break; }
      }
    }
    return targets;
  }
  // Top-frame document position captured at arm time (before the verb's
  // events), so synchronous hash/pushState changes count as evidence.
  function topPosition(view) {
    try {
      const t = (view && view.top) || view || window;
      return t.location.href + '\n' + JSON.stringify(t.history.state);
    } catch (e) { return null; }
  }
  // D-06 acceptance evidence: a MutationObserver over every root on the
  // target's chain plus focus/value/position baselines. Focus baseline
  // is taken after the driver's own focus(); value baseline is supplied
  // by the caller (before any value-set for fill, so a value that
  // changed and still holds counts, and a reverted value does not).
  // Our own highlight mutations are filtered by marker.
  function armEvidence(el, trackValue, baselineValue) {
    try {
      const doc = el.ownerDocument;
      const view = doc.defaultView || window;
      const root = el.getRootNode ? el.getRootNode() : doc;
      const active = (root && root.activeElement) || doc.activeElement;
      let baseline = null;
      if (trackValue) {
        try { baseline = baselineValue !== undefined ? baselineValue : valueOf(el); } catch (e) {}
      }
      const st = { flag: false, doc, root, el, baselineFocus: active, baseline, trackValue: !!trackValue, obs: null, topPos: topPosition(view) };
      const inHighlight = (n) => {
        try { return !!(n && n.nodeType === 1 && n.closest && n.closest('[data-lume-highlight]')); } catch (e) { return false; }
      };
      const obs = new view.MutationObserver((muts) => {
        for (const m of muts) {
          if (inHighlight(m.target)) continue;
          let own = false;
          const nodes = (m.addedNodes && [...m.addedNodes]) || [];
          const removed = (m.removedNodes && [...m.removedNodes]) || [];
          for (const n of nodes.concat(removed)) if (inHighlight(n) || (n.nodeType === 1 && n.hasAttribute && n.hasAttribute('data-lume-highlight'))) { own = true; break; }
          if (!own) { st.flag = true; return; }
        }
      });
      const opts = { childList: true, subtree: true, attributes: true, characterData: true };
      for (const t of evidenceRoots(el)) {
        try { obs.observe(t, opts); } catch (e) {}
      }
      st.obs = obs;
      if (window.__lume_evidence && window.__lume_evidence.obs) { try { window.__lume_evidence.obs.disconnect(); } catch (e) {} }
      window.__lume_evidence = st;
    } catch (e) {}
  }
  function evidence() {
    try {
      const st = window.__lume_evidence;
      // No armed state in this document: it navigated/reloaded since the
      // verb, which is itself acceptance evidence.
      if (!st) return { ok: true, value: { evidence: true, position_changed: true } };
      window.__lume_evidence = null;
      try { if (st.obs) st.obs.disconnect(); } catch (e) {}
      let ev = !!st.flag;
      try {
        const active = (st.root && st.root.activeElement) || st.doc.activeElement;
        if (active !== st.baselineFocus) ev = true;
      } catch (e) {}
      if (st.trackValue) {
        try {
          if (valueOf(st.el) !== st.baseline) ev = true;
        } catch (e) {}
      }
      let positionChanged = false;
      if (st.topPos != null) {
        const view = st.doc.defaultView || window;
        const now = topPosition(view);
        positionChanged = now != null && now !== st.topPos;
      }
      return { ok: true, value: { evidence: ev, position_changed: positionChanged } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  // Returns an error string, or null when the target is actionable. D-09.
  function prepare(el) {
    try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
    if (el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true')) return 'not_actionable:disabled';
    const r = el.getBoundingClientRect();
    if (!el.getClientRects || el.getClientRects().length === 0 || r.width === 0 || r.height === 0) return 'not_actionable:zero-rect';
    const doc = el.ownerDocument;
    let cx = r.x + r.width / 2, cy = r.y + r.height / 2;
    // D-09 across shadow/iframe boundaries: hit-test first in the
    // target's own root (document.elementsFromPoint only returns the
    // shadow host for shadow targets), then ascend host-by-host /
    // frame-by-frame checking that nothing paints above the portal
    // element (shadow host or iframe element) at the point.
    const stackAt = (root, x, y) => {
      try { return (root && root.elementsFromPoint && root.elementsFromPoint(x, y)) || []; } catch (e) { return []; }
    };
    const rootOf = (n) => { try { return (n.getRootNode && n.getRootNode()) || n.ownerDocument; } catch (e) { return n.ownerDocument; } };
    let root = rootOf(el);
    const inner = stackAt(root, cx, cy)[0] || null;
    if (inner && inner !== el && !el.contains(inner)) {
      const nm = nameFor(inner, roleFor(inner));
      return 'obscured:' + hostDesc(inner) + (nm ? ' "' + nm + '"' : '');
    }
    // Ascend every boundary: shadow root -> host, document -> frameElement
    // (iframe), in any nesting (shadow in iframe, iframe in shadow).
    // Coordinates translate by the iframe border+padding origin.
    let curRoot = root;
    while (curRoot) {
      let portal = null;
      let isFrame = false;
      if (curRoot.host) {
        portal = curRoot.host;
      } else if (curRoot.nodeType === 9 && curRoot.defaultView && curRoot.defaultView.frameElement) {
        portal = curRoot.defaultView.frameElement;
        isFrame = true;
      } else {
        break;
      }
      if (isFrame) {
        const pr = rectOf(portal);
        let padL = 0, padT = 0;
        try {
          const cs = (portal.ownerDocument.defaultView || window).getComputedStyle(portal);
          padL = parseFloat(cs.paddingLeft) || 0;
          padT = parseFloat(cs.paddingTop) || 0;
        } catch (e) {}
        cx += pr.x + (portal.clientLeft || 0) + padL;
        cy += pr.y + (portal.clientTop || 0) + padT;
      }
      const outer = rootOf(portal);
      const stack = stackAt(outer, cx, cy);
      const idx = stack.indexOf(portal);
      if (idx > 0) {
        const cover = stack[0];
        const nm = nameFor(cover, roleFor(cover));
        return 'obscured:' + hostDesc(cover) + (nm ? ' "' + nm + '"' : '');
      }
      curRoot = outer;
    }
    // Top-level viewport centre after every frame translation above:
    // the host converts THIS point for trusted NSEvent delivery.
    try { el.__lume_top_point = { x: cx, y: cy }; } catch (e) {}
    return null;
  }
  function prepareTrusted(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const err = prepare(el);
      if (err) return fail(err);
      highlight(el);
      try { if (el.focus) el.focus(); } catch (e) {}
      const p = el.__lume_top_point || { x: 0, y: 0 };
      return { ok: true, value: { x: p.x, y: p.y, tag: String(el.tagName || '').toLowerCase() } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  // Trusted-click delivery evidence: record the first mousedown/click
  // reaching the target (capture, so descendants count), with
  // isTrusted observable to the harness. Reset per arm.
  function armTrusted(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      window.__lume_trusted_hit = null;
      if (!el.__lume_trusted_armed) {
        el.__lume_trusted_armed = true;
        for (const t of ['mousedown', 'click']) {
          el.addEventListener(t, (e) => {
            if (!window.__lume_trusted_hit) {
              window.__lume_trusted_hit = { type: t, isTrusted: !!e.isTrusted, x: e.clientX, y: e.clientY };
            }
          }, true);
        }
      }
      return { ok: true, value: { armed: true } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function trustedHit() {
    try {
      const h = window.__lume_trusted_hit || null;
      return { ok: true, value: h ? { hit: true, type: h.type, isTrusted: h.isTrusted, x: h.x, y: h.y } : { hit: false } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function focusTrusted(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const err = prepare(el);
      if (err) return fail(err);
      highlight(el);
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      const editable = !!el.isContentEditable;
      const isText = (tag === 'INPUT' && type !== 'checkbox' && type !== 'radio' && type !== 'file') || tag === 'TEXTAREA';
      if (!isText && !editable) return fail('not_actionable:trusted_fill_unsupported');
      const preValue = valueOf(el);
      try { el.focus(); } catch (e) {}
      // Select existing content so trusted typing REPLACES it instead
      // of appending.
      try {
        if (isText && typeof el.setSelectionRange === 'function') {
          el.setSelectionRange(0, String(el.value == null ? '' : el.value).length);
        } else if (editable) {
          const sel = el.ownerDocument.defaultView.getSelection();
          const range = el.ownerDocument.createRange();
          range.selectNodeContents(el);
          sel.removeAllRanges(); sel.addRange(range);
        }
      } catch (e) {}
      armEvidence(el, true, preValue);
      const p = el.__lume_top_point || { x: 0, y: 0 };
      return { ok: true, value: { x: p.x, y: p.y, multiline: tag === 'TEXTAREA' || editable, preValue } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function click(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const err = prepare(el);
      if (err) return fail(err);
      highlight(el);
      try { if (el.focus) el.focus(); } catch (e) {}
      armEvidence(el, true);
      const r = el.getBoundingClientRect();
      const cx = r.x + r.width / 2, cy = r.y + r.height / 2;
      const view = el.ownerDocument.defaultView || window;
      const mk = (t, Ctor) => new (Ctor || view.MouseEvent)(t, { bubbles: true, cancelable: true, clientX: cx, clientY: cy, button: 0, view });
      for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
        el.dispatchEvent(mk(t, t.startsWith('pointer') ? (view.PointerEvent || view.MouseEvent) : view.MouseEvent));
      }
      return { ok: true, value: { clicked: true } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function nativeSetter(el) {
    const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const d = Object.getOwnPropertyDescriptor(proto, 'value');
    return d && d.set;
  }
  function fill(ref, value) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const err = prepare(el);
      if (err) return fail(err);
      highlight(el);
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      let readback;
      if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) {
        const want = value === 'true';
        try { el.focus(); } catch (e) {}
        armEvidence(el, true);
        if (!!el.checked !== want) el.click();
        readback = String(!!el.checked);
      } else if (tag === 'SELECT') {
        try { el.focus(); } catch (e) {}
        armEvidence(el, true);
        el.value = value;
        if ('selectedIndex' in el && el.selectedIndex < 0) { /* no such option: readback mismatch decides */ }
        el.dispatchEvent(new Event('change', { bubbles: true }));
        el.dispatchEvent(new Event('input', { bubbles: true }));
        readback = el.value != null ? String(el.value) : '';
      } else if (el.isContentEditable) {
        try { el.focus(); } catch (e) {}
        const baselineText = el.textContent || '';
        const sel = el.ownerDocument.defaultView.getSelection();
        const range = el.ownerDocument.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges(); sel.addRange(range);
        el.ownerDocument.execCommand('insertText', false, value);
        // Armed after execCommand (our insertion must not trip the
        // observer) but with the PRE-insert text baseline: a value that
        // changed and still holds is evidence; a revert is not.
        armEvidence(el, true, baselineText);
        readback = el.textContent || '';
      } else if (tag === 'INPUT' || tag === 'TEXTAREA') {
        try { el.focus(); } catch (e) {}
        // Baseline BEFORE setting: if the new value still holds after
        // the evidence window it is evidence; a reverted value is a
        // suspected rejection (no evidence).
        armEvidence(el, true);
        const set = nativeSetter(el);
        if (set) set.call(el, value); else el.value = value;
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
        readback = el.value != null ? String(el.value) : '';
      } else {
        return fail('not_actionable:unsupported');
      }
      const focused = el.ownerDocument.activeElement === el;
      const matches = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio'))
        ? readback === value
        : readback.trim() === String(value).trim();
      return { ok: true, value: { readback, evidence: !!(focused && matches) } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function readValue(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      return { ok: true, value: { value: valueOf(el) } };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }
  function scroll(target) {
    try {
      const pagePos = () => ({ scroll_top: window.scrollY || document.documentElement.scrollTop || 0, scroll_left: window.scrollX || document.documentElement.scrollLeft || 0 });
      if (target && target.page) {
        window.scrollBy(target.page.dx || 0, target.page.dy || 0);
        return { ok: true, value: pagePos() };
      }
      const ref = target && (target.to_ref || target.container_of);
      const el = ref && resolve(ref);
      if (!el) return fail('stale_ref');
      if (target.to_ref) {
        el.scrollIntoView({ block: 'center' });
        highlight(el);
        return { ok: true, value: pagePos() };
      }
      for (let n = el.parentElement; n; n = n.parentElement) {
        const cs = (n.ownerDocument.defaultView || window).getComputedStyle(n);
        const scrollable = ['auto', 'scroll'].includes(cs.overflowY) || ['auto', 'scroll'].includes(cs.overflowX);
        if (scrollable && (n.scrollHeight > n.clientHeight || n.scrollWidth > n.clientWidth)) {
          // scrollIntoView alone did not move the container under
          // WKWebView in the live spike (returned scrollTop 0); set the
          // container scroll directly so the ref is centred in it.
          const cr = n.getBoundingClientRect(), er = el.getBoundingClientRect();
          n.scrollTop += (er.top - cr.top) - (n.clientHeight - er.height) / 2;
          n.scrollLeft += (er.left - cr.left) - (n.clientWidth - er.width) / 2;
          return { ok: true, value: { scroll_top: n.scrollTop, scroll_left: n.scrollLeft } };
        }
      }
      // No scrollable ancestor: reported no-op (TOOL-06 flagged assumption).
      return { ok: true, value: pagePos() };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }

  // TOOL-05 probe: one cheap capped check per poll. TextPresent uses
  // case-sensitive scalar substring on ASCII-whitespace-collapsed
  // visible innerText (no folding, no normalization); empty needle
  // never matches. RefPresent reports presence + whether the ref is
  // known to the current page-side map at all.
  // Shared visible-text walker for probe/extract (TOOL-05/07): traverses
  // open shadow roots and same-origin iframes like snapshot does, resolves
  // <slot> assigned nodes exactly once (seen-set; light children already
  // walked via a slot are skipped), and skips script/style/noscript/svg/
  // form-control subtrees plus hidden/aria-hidden subtrees. tagName is
  // upper-cased first: in HTML documents SVG elements report lowercase.
  const TEXT_SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'SVG', 'INPUT', 'TEXTAREA', 'SELECT']);
  const TEXT_BLOCK = new Set(['P', 'DIV', 'LI', 'UL', 'OL', 'SECTION', 'ARTICLE', 'HEADER', 'FOOTER', 'MAIN', 'NAV', 'TABLE', 'TR', 'BLOCKQUOTE', 'PRE', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6']);
  function walkText(node, emitText, emitBreak, seen, budget) {
    if (!node || (budget && budget.n-- <= 0)) return;
    if (node.nodeType === 3) {
      if (seen.has(node)) return;
      seen.add(node);
      emitText(String(node.textContent || ''));
      return;
    }
    if (node.nodeType === 9 || node.nodeType === 11) {
      for (const child of node.childNodes) walkText(child, emitText, emitBreak, seen, budget);
      return;
    }
    if (node.nodeType !== 1 || seen.has(node)) return;
    seen.add(node);
    const tag = String(node.tagName || '').toUpperCase();
    if (TEXT_SKIP.has(tag)) return;
    if (tag === 'IFRAME') {
      let d = null;
      try { d = node.contentDocument; } catch (e) {}
      if (d && d.body) {
        emitBreak();
        walkText(d.body, emitText, emitBreak, seen, budget);
        emitBreak();
      }
      return;
    }
    if (node.getAttribute && node.getAttribute('aria-hidden') === 'true') return;
    if (node.hidden) return;
    try {
      const cs = (node.ownerDocument.defaultView || window).getComputedStyle(node);
      if (cs.display === 'none' || cs.visibility === 'hidden') return;
    } catch (e) {}
    if (tag === 'SLOT') {
      let assigned = [];
      try { assigned = node.assignedNodes ? node.assignedNodes({ flatten: true }) : []; } catch (e) {}
      const kids = assigned && assigned.length ? assigned : node.childNodes;
      for (const child of kids) walkText(child, emitText, emitBreak, seen, budget);
      return;
    }
    if (tag === 'BR') { emitBreak(); return; }
    const block = TEXT_BLOCK.has(tag);
    if (block) emitBreak();
    let sr = null;
    try { sr = node.shadowRoot; } catch (e) {}
    if (sr) {
      for (const child of sr.childNodes) walkText(child, emitText, emitBreak, seen, budget);
    }
    for (const child of node.childNodes) walkText(child, emitText, emitBreak, seen, budget);
    if (block) emitBreak();
  }
  function visibleTextCollapsed() {
    const parts = [];
    if (document.body) {
      walkText(document.body, (t) => parts.push(t), () => parts.push(' '), new Set(), { n: 200000 });
    }
    return parts.join(' ').replace(/[ \t\n\r\f\v]+/g, ' ');
  }

  function probe(cond) {
    try {
      const kind = cond && cond.kind;
      if (kind === 'ref_present') {
        const refs = window.__lume_refs;
        const known = !!(refs && refs.has(cond.value));
        const el = known ? refs.get(cond.value) : null;
        return { ok: true, value: { present: !!(el && el.isConnected), known } };
      }
      if (kind === 'text_present') {
        const needle = String(cond.value == null ? '' : cond.value);
        if (!needle) return { ok: true, value: { present: false, known: true } };
        const hay = visibleTextCollapsed();
        return { ok: true, value: { present: hay.includes(needle), known: true } };
      }
      if (kind === 'loaded') {
        return { ok: true, value: { present: document.readyState === 'complete', known: true } };
      }
      return fail('not_actionable:unsupported-condition');
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }

  // TOOL-07 extract: bounded cleaned text (block boundaries to newlines,
  // whitespace runs collapsed, script/style/noscript/svg/input subtrees
  // and display:none / aria-hidden subtrees skipped — input VALUES can
  // never appear) plus ld+json/meta structured data. Truncation counts
  // code points (for...of), never UTF-16 units, so astral chars are 1.
  function extract(maxChars) {
    try {
      const limit = Math.max(0, (maxChars | 0) || 0);
      const meta = {};
      const metaSel = [
        ['og:title', 'meta[property="og:title"]', 'content'],
        ['og:description', 'meta[property="og:description"]', 'content'],
        ['description', 'meta[name="description"]', 'content'],
        ['canonical', 'link[rel="canonical"]', 'href'],
      ];
      for (const [key, sel, attr] of metaSel) {
        const el = document.querySelector(sel);
        const v = el && el.getAttribute(attr);
        if (v) meta[key] = v;
      }
      const jsonLd = [];
      let ldChars = 0;
      const scripts = document.querySelectorAll('script[type="application/ld+json"]');
      for (const s of scripts) {
        ldChars += (s.textContent || '').length;
        if (ldChars > 50000) break;
        try { jsonLd.push(JSON.parse(s.textContent || '')); } catch (e) { /* failures skipped */ }
      }
      let out = '';
      if (document.body) {
        walkText(
          document.body,
          (t) => { out += t.replace(/[ \t\r\n\f\v]+/g, ' '); },
          () => { out += '\n'; },
          new Set(),
          { n: 200000 }
        );
      }
      let full = out.replace(/[ \t]+/g, ' ').replace(/ ?\n ?/g, '\n').replace(/\n{2,}/g, '\n\n');
      full = full.replace(/^\n+/, '').replace(/\n+$/, '').replace(/^ +/, '').replace(/ +$/, '');
      let text = '';
      let omitted = 0;
      let count = 0;
      for (const ch of full) {
        if (count < limit) { text += ch; count++; }
        else omitted++;
      }
      return {
        ok: true,
        value: {
          text,
          truncated: omitted > 0,
          omitted_chars: omitted,
          structured: { json_ld: jsonLd, meta },
        },
      };
    } catch (e) { return fail(String(e && e.message ? e.message : e)); }
  }

  function snapshot() {
    try {
      const visible = [], offViewport = [], unseen = [];
      const recordedClosed = new Set();
      function visit(el, view) {
        const tag = el.tagName;
        if (tag === 'CANVAS') {
          const r = rectOf(el);
          if (r.width > 0 && r.height > 0) unseen.push({ kind: 'canvas', rect: r });
        }
        if (tag === 'IFRAME') {
          let doc = null, xorigin = false;
          try { doc = el.contentDocument; } catch (e) { xorigin = true; }
          // WKWebView returns null (not a throw) for cross-origin access
          // (Q/spike verdict): a src-bearing frame with no readable
          // document is unseen, never silently skipped.
          if (!xorigin && !doc && el.src && !el.src.startsWith('about:') && !el.src.startsWith('data:')) xorigin = true;
          if (xorigin) {
            unseen.push({ kind: 'cross_origin_iframe', src: el.src || '', rect: rectOf(el) });
          } else if (doc && doc.documentElement) {
            visit(doc.documentElement, doc.defaultView || view);
          }
          return; // iframe children are its document, handled above
        }
        if (tag === 'FRAME') return;
        const role = roleFor(el);
        if (role && isVisible(el, view)) {
          let active = false;
          try {
            const root = el.getRootNode ? el.getRootNode() : null;
            active = (root && root.activeElement === el) || el.ownerDocument.activeElement === el;
          } catch (e) {}
          const node = {
            role, name: nameFor(el, role), value: nodeValue(el),
            disabled: !!(el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true')),
            checked: !!(el.checked || (el.getAttribute && el.getAttribute('aria-checked') === 'true')),
            expanded: !!(el.getAttribute && el.getAttribute('aria-expanded') === 'true'),
            selected: !!(el.selected || (el.getAttribute && el.getAttribute('aria-selected') === 'true')),
            focused: active,
          };
          if (tag === 'INPUT') node.input_type = (el.type || 'text').toLowerCase();
          if (inViewport(el, view)) visible.push([el, node]); else offViewport.push([el, node]);
        }
        // Open shadow root: traverse. Closed or absent handled below.
        let sr = null;
        try { sr = el.shadowRoot; } catch (e) {}
        if (sr) {
          for (const child of sr.children) visit(child, view);
        }
        for (const child of el.children) visit(child, view);
      }
      visit(document.documentElement, window);
      // Closed shadow roots: recorder only (Q2, proven). The former
      // hyphenated-tag heuristic flagged every custom element without a
      // shadow root (false positives on github.com/angular.dev) and is
      // removed. Known blind spot: closed DECLARATIVE shadow roots
      // created by the HTML parser are not detected.
      // Only connected hosts are reported; dead/removed entries are pruned.
      for (let i = shadowHosts.length - 1; i >= 0; i--) {
        const el = shadowHosts[i].ref && shadowHosts[i].ref.deref();
        if (!el || !el.isConnected) { shadowHosts.splice(i, 1); continue; }
        if (shadowHosts[i].mode === 'closed' && !recordedClosed.has(el)) {
          recordedClosed.add(el);
          unseen.push({ kind: 'closed_shadow_root', host: hostDesc(el) });
        }
      }
      const ordered = visible.concat(offViewport);
      const kept = ordered.slice(0, CAP);
      const refs = new Map();
      const nodes = kept.map((pair, i) => {
        const ref = 'e' + (i + 1);
        refs.set(ref, pair[0]);
        pair[1].ref_id = ref;
        return pair[1];
      });
      window.__lume_refs = refs; // replaced wholesale every snapshot (D-01)
      const omitted = ordered.length - kept.length;
      return {
        ok: true,
        value: {
          nodes,
          truncated: omitted > 0 ? { omitted, hint: 'scroll or scope' } : null,
          unseen,
        },
      };
    } catch (e) {
      return { ok: false, error: String(e && e.message ? e.message : e) };
    }
  }
  window.__lume_page_driver = { snapshot, click, fill, readValue, prepareTrusted, armTrusted, trustedHit, focusTrusted, scroll, evidence, probe, extract };
})();
