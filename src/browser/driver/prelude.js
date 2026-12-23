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
    if (el.isContentEditable) return 'textbox';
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
    try {
      const doc = el.ownerDocument;
      const r = el.getBoundingClientRect();
      const host = doc.createElement('div');
      host.style.cssText = 'position:fixed;left:' + r.x + 'px;top:' + r.y + 'px;width:' + r.width + 'px;height:' + r.height + 'px;pointer-events:none;z-index:2147483647;margin:0;padding:0';
      const sr = host.attachShadow({ mode: 'open' });
      sr.innerHTML = '<style>:host{display:block;width:100%;height:100%}div{width:100%;height:100%;box-sizing:border-box;outline:2px solid #4da3ff;outline-offset:2px}</style><div></div>';
      (doc.body || doc.documentElement).appendChild(host);
      setTimeout(() => { try { host.remove(); } catch (e) {} }, 600);
    } catch (e) {}
  }
  // Returns an error string, or null when the target is actionable. D-09.
  function prepare(el) {
    try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
    if (el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true')) return 'not_actionable:disabled';
    const r = el.getBoundingClientRect();
    if (!el.getClientRects || el.getClientRects().length === 0 || r.width === 0 || r.height === 0) return 'not_actionable:zero-rect';
    const doc = el.ownerDocument;
    const view = doc.defaultView || window;
    const cx = r.x + r.width / 2, cy = r.y + r.height / 2;
    let hit = null;
    try { hit = doc.elementsFromPoint(cx, cy)[0] || null; } catch (e) {}
    if (hit && hit !== el && !el.contains(hit)) {
      const nm = nameFor(hit, roleFor(hit));
      return 'obscured:' + hostDesc(hit) + (nm ? ' "' + nm + '"' : '');
    }
    return null;
  }
  function click(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const err = prepare(el);
      if (err) return fail(err);
      highlight(el);
      try { if (el.focus) el.focus(); } catch (e) {}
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
        if (!!el.checked !== want) el.click();
        readback = String(!!el.checked);
      } else if (tag === 'SELECT') {
        try { el.focus(); } catch (e) {}
        el.value = value;
        if ('selectedIndex' in el && el.selectedIndex < 0) { /* no such option: readback mismatch decides */ }
        el.dispatchEvent(new Event('change', { bubbles: true }));
        el.dispatchEvent(new Event('input', { bubbles: true }));
        readback = el.value != null ? String(el.value) : '';
      } else if (el.isContentEditable) {
        try { el.focus(); } catch (e) {}
        const sel = el.ownerDocument.defaultView.getSelection();
        const range = el.ownerDocument.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges(); sel.addRange(range);
        el.ownerDocument.execCommand('insertText', false, value);
        readback = el.textContent || '';
      } else if (tag === 'INPUT' || tag === 'TEXTAREA') {
        try { el.focus(); } catch (e) {}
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
      // Closed shadow roots: recorder first (Q2), heuristic fallback for
      // hyphenated hosts with an unreadable shadowRoot and a real rect.
      // Only connected hosts are reported; dead/removed entries are pruned.
      for (let i = shadowHosts.length - 1; i >= 0; i--) {
        const el = shadowHosts[i].ref && shadowHosts[i].ref.deref();
        if (!el || !el.isConnected) { shadowHosts.splice(i, 1); continue; }
        if (shadowHosts[i].mode === 'closed' && !recordedClosed.has(el)) {
          recordedClosed.add(el);
          unseen.push({ kind: 'closed_shadow_root', host: hostDesc(el) });
        }
      }
      const els = document.querySelectorAll('*');
      for (const el of els) {
        if (recordedClosed.has(el)) continue;
        const tag = el.tagName || '';
        if (!tag.includes('-')) continue;
        let sr = null;
        try { sr = el.shadowRoot; } catch (e) {}
        if (sr) continue;
        const r = rectOf(el);
        if (r.width > 0 && r.height > 0) unseen.push({ kind: 'closed_shadow_root', host: hostDesc(el) });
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
  window.__lume_page_driver = { snapshot, click, fill, scroll };
})();
