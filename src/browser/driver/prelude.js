// Lume PageDriver prelude (TOOL-01). Installed at document-start as a
// WKUserScript in a dedicated named WKContentWorld on macOS (isolated
// from the page's JS world: page overwrites/patches cannot reach this
// globals, prototypes or expandos), or as a wry init script elsewhere.
// All state lives in this closure; the public API object is frozen and
// non-configurable. No eval / new Function (strict CSP). Verbs return
// {ok:true,value} | {ok:false,error}; never throw.
// Intrinsics are captured at install time (document start, before any
// page script runs in this world) so later prototype patches — in a
// shared-prototype world — cannot redirect driver operations.
(() => {
  if (window.__lume_page_driver) return;
  const _Map = Map, _Set = Set, _WeakSet = WeakSet;
  const _str = String, _arrIsArray = Array.isArray;
  const nativeGBCR = Element.prototype.getBoundingClientRect;
  const nativeClick = HTMLElement.prototype.click;
  const nativeInputValueSet = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  const nativeTextareaValueSet = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
  const NativeMutationObserver = window.MutationObserver;
  const nativeElementsFromPoint = Document.prototype.elementsFromPoint;
  const nativeShadowElementsFromPoint = (typeof ShadowRoot !== 'undefined' && ShadowRoot.prototype && ShadowRoot.prototype.elementsFromPoint) || null;
  const nativeGetComputedStyle = window.getComputedStyle;
  const nativeFocus = HTMLElement.prototype.focus;
  const nativePreventDefault = typeof Event !== 'undefined' && Event.prototype ? Event.prototype.preventDefault : null;
  const nativeStopImmediatePropagation = typeof Event !== 'undefined' && Event.prototype ? Event.prototype.stopImmediatePropagation : null;
  const nativeComposedPath = typeof Event !== 'undefined' && Event.prototype ? Event.prototype.composedPath : null;

  const CAP = 500;
  const VALUE_CAP = 1000;      // code points per Node.value
  const UNSEEN_CAP = 50;
  const NAME_CAP = 120;
  const SECRET_AUTOCOMPLETE = new _Set(['current-password', 'new-password', 'one-time-code']);
  const BUTTON_INPUT_TYPES = new _Set(['submit', 'button', 'image', 'reset']);
  const LANDMARKS = { NAV: 'navigation', MAIN: 'main', HEADER: 'banner', FOOTER: 'contentinfo', ASIDE: 'complementary', FORM: 'form', SECTION: 'region' };
  const INPUT_ROLES = { text: 'textbox', search: 'searchbox', email: 'textbox', tel: 'textbox', url: 'textbox', password: 'textbox', number: 'spinbutton', range: 'slider', checkbox: 'checkbox', radio: 'radio', button: 'button', submit: 'button', reset: 'button', image: 'button' };

  // Closure state (never on window; the page cannot rewrite it).
  let refs = new _Map();          // refId -> element, replaced per snapshot
  let evidenceSt = null;          // armed D-06 evidence
  let trustedHitRec = null;       // trusted-hit record
  let trustedGuard = null;        // armed capture-phase guard for trusted click/type
  const guardedWindows = new _WeakSet();
  const armedTrusted = new _WeakSet();
  const secretEls = new _WeakSet(); // every element ever seen as password
  // Recently removed secret inputs ({id,name,scope}), for the
  // framework-replaces-the-node-on-reveal case (bounded).
  const recentRemovedSecrets = [];

  function capCP(s, n) {
    // Cap by code points, never splitting surrogate pairs.
    let out = '', count = 0;
    for (const ch of _str(s == null ? '' : s)) {
      if (count >= n) return { text: out, truncated: true };
      out += ch; count++;
    }
    return { text: out, truncated: false };
  }
  function clean(s) { return _str(s == null ? '' : s).replace(/\s+/g, ' ').trim().slice(0, NAME_CAP); }
  function rectOf(el) {
    try { const r = nativeGBCR.call(el); return { x: r.x, y: r.y, width: r.width, height: r.height }; }
    catch (e) { return { x: 0, y: 0, width: 0, height: 0 }; }
  }
  function styleOf(el) {
    try { return nativeGetComputedStyle.call(el.ownerDocument.defaultView || window, el); }
    catch (e) { return null; }
  }
  function hostDesc(el) {
    let d = (_str(el.tagName || 'unknown')).toLowerCase();
    if (el.id) d += '#' + el.id;
    return d;
  }
  function textOf(el) {
    try { return clean(el.innerText || el.textContent || ''); } catch (e) { return ''; }
  }
  // Secret classification: current password type, ever-password (same
  // element object toggled to text, tracked from document start — see
  // trackSecrets below), secret autocomplete tokens, a DOM marker set
  // by whichever frame's prelude saw the element as secret, or a
  // replacement matching a recently removed secret input.
  function secretAutocomplete(el) {
    try {
      const ac = el.getAttribute && el.getAttribute('autocomplete');
      if (!ac) return false;
      const toks = ac.toLowerCase().split(/\s+/);
      for (const t of toks) if (SECRET_AUTOCOMPLETE.has(t)) return true;
    } catch (e) {}
    return false;
  }
  function markSecret(el) {
    try { secretEls.add(el); } catch (e) {}
    // DOM marker: visible to the top frame's prelude when this element
    // lives in an iframe whose own prelude marked it (all frames get
    // the user script). Safe direction only: hiding a value.
    try {
      if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') {
        if (!el.hasAttribute('data-lume-secret')) el.setAttribute('data-lume-secret', '1');
      }
    } catch (e) {}
  }
  function secretScope(el) {
    try { return el.form || el.parentNode || null; } catch (e) { return null; }
  }
  function matchRemovedSecret(el) {
    try {
      if (!recentRemovedSecrets.length) return false;
      const scope = secretScope(el);
      if (!scope) return false;
      for (const r of recentRemovedSecrets) {
        if (r.scope !== scope) continue;
        if ((r.id && el.id === r.id) || (r.name && el.name === r.name)) return true;
      }
    } catch (e) {}
    return false;
  }
  function isSecret(el) {
    try {
      const tag = el.tagName;
      if (tag !== 'INPUT' && tag !== 'TEXTAREA') return false;
      if (secretEls.has(el)) { markSecret(el); return true; }
      if (el.getAttribute && el.getAttribute('data-lume-secret') != null) { secretEls.add(el); return true; }
      if (tag === 'INPUT' && (el.type || '').toLowerCase() === 'password') { markSecret(el); return true; }
      if (secretAutocomplete(el)) { markSecret(el); return true; }
      if (matchRemovedSecret(el)) { markSecret(el); return true; }
    } catch (e) {}
    return false;
  }
  const observedRoots = new _WeakSet();
  function observeRoot(rootNode) {
    if (!rootNode || observedRoots.has(rootNode)) return;
    observedRoots.add(rootNode);
    try {
      new NativeMutationObserver(secretMutationCb).observe(rootNode, { subtree: true, childList: true, attributes: true, attributeFilter: ['type', 'autocomplete', 'data-lume-shadow-host'] });
    } catch (e) {}
  }
  function secretMutationCb(muts) {
    for (const m of muts) {
      try {
        if (m.type === 'attributes') {
          if (m.target && m.target.nodeType === 1) {
            inspectForSecret(m.target);
            // Recorder signalled a newly attached open shadow root.
            try {
              if (m.target.shadowRoot && m.target.hasAttribute('data-lume-shadow-host')) {
                observeRoot(m.target.shadowRoot);
                walkElements(m.target, inspectForSecret);
              }
            } catch (e) {}
          }
        } else if (m.type === 'childList') {
          for (const n of m.removedNodes) walkElements(n, (el) => noteRemovedSecret(el, m.target));
          for (const n of m.addedNodes) walkElements(n, inspectForSecret);
        }
      } catch (e) {}
    }
  }
  // Bounded subtree walk (elements, open shadow roots, same-origin
  // iframe documents) invoking fn on each element. Discovered shadow
  // roots and iframe documents get their own attribute observer:
  // a reveal click inside a shadow root toggles `type` while the
  // field is unfocused, which neither the document observer nor
  // focusin/beforeinput can see. Per-mutation work stays limited to
  // added/removed subtrees and type/autocomplete targets.
  function walkElements(root, fn) {
    const budget = { n: 10000 };
    const stack = [root];
    while (stack.length && budget.n-- > 0) {
      const node = stack.pop();
      if (!node || node.nodeType !== 1) continue;
      try { fn(node); } catch (e) {}
      let sr = null;
      try { sr = node.shadowRoot; } catch (e) {}
      if (sr) { observeRoot(sr); for (const c of sr.children) stack.push(c); }
      try { if (node.ownerDocument && node === node.ownerDocument.documentElement) observeRoot(node); } catch (e) {}
      if (node.tagName === 'IFRAME') {
        let d = null;
        try { d = node.contentDocument; } catch (e) {}
        if (d && d.documentElement) stack.push(d.documentElement);
        continue;
      }
      const kids = node.children;
      if (kids) for (let i = kids.length - 1; i >= 0; i--) stack.push(kids[i]);
    }
  }
  function inspectForSecret(el) {
    // Cheap: only form fields can be secret.
    if (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA') return;
    if (secretEls.has(el)) { markSecret(el); return; }
    try {
      if (el.getAttribute && el.getAttribute('data-lume-secret') != null) { secretEls.add(el); return; }
    } catch (e) {}
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password') { markSecret(el); return; }
    if (secretAutocomplete(el)) { markSecret(el); return; }
    if (matchRemovedSecret(el)) markSecret(el);
  }
  function noteRemovedSecret(el, scopeRoot) {
    if (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA') return;
    let id = '', name = '';
    try { id = el.id || ''; name = el.name || ''; } catch (e) {}
    if (!id && !name) return;
    let known = false;
    try { known = secretEls.has(el); } catch (e) {}
    if (!known) {
      try { known = !!(el.getAttribute && el.getAttribute('data-lume-secret') != null); } catch (e) {}
    }
    if (!known && el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password') known = true;
    if (!known && secretAutocomplete(el)) known = true;
    if (!known) return;
    recentRemovedSecrets.push({ id, name, scope: secretScope(el) || scopeRoot });
    if (recentRemovedSecrets.length > 50) recentRemovedSecrets.shift();
  }
  // Track secret fields from document start, so a password revealed
  // (type toggle, focus+toggle in shadow, node replacement) BEFORE the
  // first snapshot is still remembered. Per-mutation work is limited to
  // added/removed subtrees and type/autocomplete attribute targets.
  function trackSecrets() {
    observeRoot(document.documentElement);
    // Capture listeners reach fields inside open shadow roots via the
    // composed path without observing every shadow root.
    try {
      const onEvent = (e) => {
        try {
          const path = e.composedPath ? e.composedPath() : null;
          const t = path && path[0];
          if (t && t.nodeType === 1) inspectForSecret(t);
        } catch (err) {}
      };
      document.addEventListener('focusin', onEvent, true);
      document.addEventListener('beforeinput', onEvent, true);
    } catch (e) {}
    // Elements that already exist (late re-ensure after parse).
    try { if (document.documentElement) walkElements(document.documentElement, inspectForSecret); } catch (e) {}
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
      const cs = styleOf(el);
      return cs && cs.display !== 'none' && cs.visibility !== 'hidden';
    } catch (e) { return false; }
  }
  function inViewport(el, view) {
    const r = rectOf(el);
    return r.x + r.width > 0 && r.y + r.height > 0 && r.x < view.innerWidth && r.y < view.innerHeight;
  }
  // Returns {value, truncated}. Secret values are null here AND flagged
  // by the caller so the host decoder re-nulls independently.
  function nodeValue(el) {
    const tag = el.tagName;
    if (isSecret(el)) return { value: null, truncated: false };
    let raw = null;
    if (tag === 'SELECT') { try { raw = el.value != null ? _str(el.value) : null; } catch (e) { return { value: null, truncated: false }; } }
    else if (tag === 'INPUT' || tag === 'TEXTAREA') { try { raw = el.value != null ? _str(el.value) : null; } catch (e) { return { value: null, truncated: false }; } }
    else return { value: null, truncated: false };
    if (raw == null) return { value: null, truncated: false };
    const c = capCP(raw, VALUE_CAP);
    return { value: c.text, truncated: c.truncated };
  }

  function fail(error) { return { ok: false, error }; }
  function resolve(ref) {
    const el = refs.get(ref);
    if (!el || !el.isConnected) return null;
    return el;
  }
  function highlight(el) {
    try {
      const doc = el.ownerDocument;
      const r = rectOf(el);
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
  function valueOf(el) {
    try {
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) return _str(!!el.checked);
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return _str(el.value != null ? el.value : '');
      return el.textContent || '';
    } catch (e) { return ''; }
  }
  function evidenceRoots(el) {
    const targets = [];
    let node = el;
    const seen = new _Set();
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
  function topPosition(view) {
    try {
      const t = (view && view.top) || view || window;
      return t.location.href + '\n' + JSON.stringify(t.history.state);
    } catch (e) { return null; }
  }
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
      const obs = new NativeMutationObserver((muts) => {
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
      if (evidenceSt && evidenceSt.obs) { try { evidenceSt.obs.disconnect(); } catch (e) {} }
      evidenceSt = st;
    } catch (e) {}
  }
  function evidence() {
    try {
      const st = evidenceSt;
      if (!st) return { ok: true, value: { evidence: true, position_changed: true } };
      evidenceSt = null;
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
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  function stackAt(rootNode, x, y) {
    try {
      if (!rootNode) return [];
      if (rootNode.nodeType === 11) {
        if (nativeShadowElementsFromPoint) return nativeShadowElementsFromPoint.call(rootNode, x, y) || [];
        if (typeof rootNode.elementsFromPoint === 'function') return rootNode.elementsFromPoint(x, y) || [];
      }
      if (nativeElementsFromPoint) return nativeElementsFromPoint.call(rootNode, x, y) || [];
    } catch (e) {}
    return [];
  }
  function topDocOf(el) {
    try {
      const view = el && el.ownerDocument && el.ownerDocument.defaultView;
      if (view && view.top && view.top.document) return view.top.document;
    } catch (e) {}
    return (el && el.ownerDocument) || document;
  }
  // Walk down through open shadow roots and same-origin frames to find the real hit element.
  function deepHitElement(startDoc, x, y, stopAtEl) {
    let curRoot = startDoc;
    let cx = x, cy = y;
    let hit = null;
    for (let depth = 0; depth < 24; depth++) {
      const stack = stackAt(curRoot, cx, cy);
      const next = stack[0] || null;
      if (!next || next === hit) break;
      hit = next;
      if (hit === stopAtEl && hit.tagName === 'IFRAME') break;
      let sr = null;
      try { sr = hit.shadowRoot; } catch (e) {}
      if (sr) {
        curRoot = sr;
        continue;
      }
      if (hit.tagName === 'IFRAME') {
        let subDoc = null;
        try { subDoc = hit.contentDocument; } catch (e) {}
        if (subDoc) {
          const pr = rectOf(hit);
          let padL = 0, padT = 0;
          try {
            const cs = styleOf(hit);
            padL = parseFloat(cs.paddingLeft) || 0;
            padT = parseFloat(cs.paddingTop) || 0;
          } catch (e) {}
          cx = cx - pr.x - (hit.clientLeft || 0) - padL;
          cy = cy - pr.y - (hit.clientTop || 0) - padT;
          curRoot = subDoc;
          continue;
        }
        break;
      }
      break;
    }
    return hit;
  }
  // Verify that the innermost element under the point matches expected facts and is not an alien iframe.
  function verifyHitTarget(el, p, expected, opts) {
    const exp = (expected !== undefined && expected !== null) ? expected : null;
    if (exp && !factsEqual(computeActionFacts(el), exp)) return { err: 'action_changed', hit: null };
    const hit = deepHitElement(topDocOf(el), p.x, p.y, el);
    if (!hit) return { err: null, hit: el };
    if (hit.tagName === 'IFRAME' && hit !== el) return { err: 'obscured:iframe', hit };
    if (hit.ownerDocument && el.ownerDocument && hit.ownerDocument !== el.ownerDocument && hit !== el) {
      return { err: 'obscured:iframe', hit };
    }
    // A label hitting its own control (e.g. wrapping a checkbox or button) is the intended target.
    const ctrl = el.tagName === 'LABEL' ? labelControl(el) : null;
    if (ctrl && (hit === ctrl || actionTarget(hit) === ctrl)) {
      return { err: null, hit };
    }
    // Filling a contenteditable editor may hit an inline child (e.g. a link) at its centre.
    if (opts && opts.forFill && el.isContentEditable && el.contains(hit)) {
      return { err: null, hit };
    }
    if (hit !== el && actionTarget(hit) !== actionTarget(el)) return { err: 'action_changed', hit };
    if (exp && !factsEqual(computeActionFacts(hit), exp)) return { err: 'action_changed', hit };
    return { err: null, hit };
  }
  // Returns {err, x, y, localX, localY, inSelect}: top-level viewport centre after every
  // shadow / iframe boundary translation. No element expando is written.
  function prepare(el) {
    const bad = (err) => ({ err, x: 0, y: 0, localX: 0, localY: 0, inSelect: false });
    try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
    if (el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true')) return bad('not_actionable:disabled');
    const r = rectOf(el);
    if (!el.getClientRects || el.getClientRects().length === 0 || r.width === 0 || r.height === 0) return bad('not_actionable:zero-rect');
    let cx = r.x + r.width / 2, cy = r.y + r.height / 2;
    const localX = cx, localY = cy;
    const rootOf = (n) => { try { return (n.getRootNode && n.getRootNode()) || n.ownerDocument; } catch (e) { return n.ownerDocument; } };
    let root = rootOf(el);
    const inner = stackAt(root, cx, cy)[0] || null;
    const inSelect = !!(el.closest && el.closest('select'));
    if (inner && inner !== el && !el.contains(inner)) {
      const nm = nameFor(inner, roleFor(inner));
      return bad('obscured:' + hostDesc(inner) + (nm ? ' "' + nm + '"' : ''));
    }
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
          const cs = styleOf(portal);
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
        return bad('obscured:' + hostDesc(cover) + (nm ? ' "' + nm + '"' : ''));
      }
      curRoot = outer;
    }
    return { err: null, x: cx, y: cy, localX, localY, inSelect };
  }
  function parentAcrossShadow(el) {
    if (!el) return null;
    if (el.parentElement) return el.parentElement;
    try {
      const root = el.getRootNode && el.getRootNode();
      if (root && root.host) return root.host;
    } catch (e) {}
    return null;
  }
  function labelControl(label) {
    if (!label || label.tagName !== 'LABEL') return null;
    try { if (label.control) return label.control; } catch (e) {}
    try {
      const fid = label.getAttribute && label.getAttribute('for');
      if (fid) {
        const root = label.getRootNode && label.getRootNode();
        if (root && typeof root.getElementById === 'function') {
          const t = root.getElementById(fid);
          if (t) return t;
        }
        if (label.ownerDocument) {
          const t = label.ownerDocument.getElementById(fid);
          if (t) return t;
        }
      }
      if (label.querySelector) {
        return label.querySelector('button, input, select, textarea');
      }
    } catch (e) {}
    return null;
  }
  function formOf(el) {
    if (!el) return null;
    try { if (el.form) return el.form; } catch (e) {}
    try {
      const fid = el.getAttribute && el.getAttribute('form');
      if (fid) {
        const root = el.getRootNode && el.getRootNode();
        const found = (root && typeof root.getElementById === 'function' && root.getElementById(fid))
          || (el.ownerDocument && el.ownerDocument.getElementById(fid));
        if (found && found.tagName === 'FORM') return found;
      }
    } catch (e) {}
    let cur = parentAcrossShadow(el);
    while (cur) {
      if (cur.tagName === 'FORM') return cur;
      cur = parentAcrossShadow(cur);
    }
    return null;
  }
  function isSubmitControl(el) {
    if (!el) return false;
    const tag = el.tagName;
    if (tag === 'BUTTON') {
      const t = (el.getAttribute && el.getAttribute('type')) || '';
      const norm = t.trim().toLowerCase();
      // In HTML, button with missing/invalid/submit type submits its form.
      if (norm === 'button' || norm === 'reset') return false;
      return !!formOf(el);
    }
    if (tag === 'INPUT') {
      const t = (el.type || '').toLowerCase();
      if (t === 'submit' || t === 'image') return !!formOf(el);
    }
    return false;
  }
  function isActionableAncestor(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName;
    if (tag === 'BUTTON' || tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || tag === 'LABEL' || tag === 'SUMMARY' || tag === 'IFRAME') return true;
    if (tag === 'A' && el.hasAttribute && el.hasAttribute('href')) return true;
    const r = (el.getAttribute && clean(el.getAttribute('role'))) ? clean(el.getAttribute('role')).split(' ')[0].toLowerCase() : '';
    if (r === 'button' || r === 'link' || r === 'menuitem' || r === 'menuitemcheckbox' || r === 'menuitemradio'
      || r === 'option' || r === 'tab' || r === 'switch' || r === 'checkbox' || r === 'radio'
      || r === 'textbox' || r === 'searchbox' || r === 'combobox' || r === 'spinbutton') {
      return true;
    }
    if (el.isContentEditable) {
      const host = el.closest ? el.closest('[contenteditable]:not([contenteditable="false"])') : null;
      if (host === el) return true;
    }
    return false;
  }
  function actionTarget(el) {
    let cur = el;
    while (cur) {
      if (isActionableAncestor(cur)) return cur;
      cur = parentAcrossShadow(cur);
    }
    return el;
  }
  function isButtonLikeControl(el) {
    if (!el) return false;
    if (el.tagName === 'BUTTON') return true;
    if (el.tagName === 'INPUT') return BUTTON_INPUT_TYPES.has((el.type || '').toLowerCase());
    return false;
  }
  function isRoleButton(el) {
    if (!el || !el.getAttribute) return false;
    const r = clean(el.getAttribute('role'));
    return !!r && r.split(' ')[0].toLowerCase() === 'button';
  }
  function joinActionParts(rawParts) {
    const uniq = [];
    const seen = new _Set();
    for (const p of rawParts) {
      const c = clean(p);
      if (!c) continue;
      const key = c.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      uniq.push(c);
    }
    if (!uniq.length) return '';
    if (uniq.length === 1) return uniq[0];
    const joined = uniq.join(' ');
    if (joined.length <= NAME_CAP) return joined;
    // Preserve every differing part within NAME_CAP so padding in one cannot push out another.
    const budget = NAME_CAP - (uniq.length - 1);
    const share = Math.max(1, Math.floor(budget / uniq.length));
    let left = budget;
    const capped = uniq.map(() => '');
    const longIdx = [];
    for (let i = 0; i < uniq.length; i++) {
      if (uniq[i].length <= share) {
        capped[i] = uniq[i];
        left -= uniq[i].length;
      } else {
        longIdx.push(i);
      }
    }
    if (longIdx.length) {
      const each = Math.max(1, Math.floor(left / longIdx.length));
      for (const i of longIdx) capped[i] = uniq[i].slice(0, each).trim();
    }
    return clean(capped.filter(Boolean).join(' '));
  }
  // Collect descendant img[alt] and svg title text via bounded walk (works in WebKit and Node mocks).
  function descendantAltAndSvgTitle(el) {
    const out = [];
    const stack = [];
    let budget = 200;
    const pushKids = (node, inSvg) => {
      let sr = null;
      try { sr = node.shadowRoot; } catch (e) {}
      if (sr && sr.children) {
        for (let i = sr.children.length - 1; i >= 0; i--) stack.push([sr.children[i], inSvg]);
      }
      if (node.children) {
        for (let i = node.children.length - 1; i >= 0; i--) stack.push([node.children[i], inSvg]);
      }
    };
    pushKids(el, _str(el.tagName || '').toUpperCase() === 'SVG');
    while (stack.length && budget-- > 0) {
      const [node, inSvg] = stack.pop();
      if (!node || node.nodeType !== 1) continue;
      if (node.hidden) continue;
      try {
        if (node.getAttribute && node.getAttribute('aria-hidden') === 'true') continue;
        const cs = styleOf(node);
        if (cs && (cs.display === 'none' || cs.visibility === 'hidden')) continue;
      } catch (e) {}
      const tag = _str(node.tagName || '').toUpperCase();
      if (tag === 'IMG') {
        const alt = clean(node.getAttribute && node.getAttribute('alt'));
        if (alt) out.push(alt);
        continue;
      }
      if (tag === 'TITLE' && inSvg) {
        const t = clean(node.textContent || '');
        if (t) out.push(t);
        continue;
      }
      pushKids(node, inSvg || tag === 'SVG');
    }
    return joinActionParts(out);
  }
  // Returns { name, visible_name } for action facts only (snapshot nameFor stays unchanged).
  function actionNamesFor(el, role) {
    if (!el) return { name: '', visible_name: '' };
    const tag = el.tagName;
    const itype = tag === 'INPUT' ? (el.type || 'text').toLowerCase() : '';
    const isTypedField = (!!el.isContentEditable && role !== 'button') || tag === 'TEXTAREA'
      || (tag === 'INPUT' && itype !== 'submit' && itype !== 'button' && itype !== 'reset' && itype !== 'image' && itype !== 'checkbox' && itype !== 'radio');
    if (isTypedField) {
      // Never read typed text or values from editable fields.
      const aria = clean(el.getAttribute && el.getAttribute('aria-label'));
      let lbText = '';
      const lb = el.getAttribute && el.getAttribute('aria-labelledby');
      if (lb) {
        const doc = el.ownerDocument;
        const parts = lb.split(/\s+/).map(id => { const t = doc && doc.getElementById(id); return t ? textOf(t) : ''; }).filter(Boolean);
        if (parts.length) lbText = clean(parts.join(' '));
      }
      let lblText = '';
      if (el.id && el.ownerDocument) {
        try {
          const l = el.ownerDocument.querySelector('label[for="' + CSS.escape(el.id) + '"]');
          if (l) lblText = textOf(l);
        } catch (e) {}
      }
      if (!lblText) {
        const wrap = el.closest && el.closest('label');
        if (wrap) lblText = textOf(wrap);
      }
      const ph = clean(el.getAttribute && el.getAttribute('placeholder'));
      const title = clean(el.getAttribute && el.getAttribute('title'));
      // Exclude placeholder from `name` so placeholder-only focus updates never trigger action_changed.
      const stable = aria || lbText || lblText || title || '';
      return { name: stable, visible_name: stable || ph || '' };
    }
    const aria = clean(el.getAttribute && el.getAttribute('aria-label'));
    let lbText = '';
    const lb = el.getAttribute && el.getAttribute('aria-labelledby');
    if (lb) {
      const doc = el.ownerDocument;
      const parts = lb.split(/\s+/).map(id => { const t = doc && doc.getElementById(id); return t ? textOf(t) : ''; }).filter(Boolean);
      if (parts.length) lbText = clean(parts.join(' '));
    }
    let visible = '';
    if (tag === 'INPUT' && (itype === 'submit' || itype === 'button' || itype === 'reset')) {
      visible = clean(el.value);
    } else if (tag === 'INPUT' && itype === 'image') {
      visible = clean(el.getAttribute && el.getAttribute('alt')) || clean(el.value);
    } else if (tag !== 'SELECT' && role !== 'listbox' && role !== 'combobox') {
      visible = textOf(el);
    }
    const ownAlt = clean(el.getAttribute && el.getAttribute('alt'));
    const descAlt = joinActionParts([ownAlt, descendantAltAndSvgTitle(el)]);
    let fallback = '';
    if (!visible && !descAlt && !aria && !lbText) {
      fallback = nameFor(el, role) || '';
    }
    const name = joinActionParts([visible, descAlt, aria, lbText, fallback]);
    // Card shows visible text first; when aria-label differs, show visible text.
    const visible_name = visible || descAlt || aria || lbText || fallback || '';
    return { name, visible_name };
  }
  function hasCardAutocomplete(el) {
    try {
      const ac = clean(el.getAttribute && el.getAttribute('autocomplete')).toLowerCase();
      if (!ac) return false;
      return ac.split(/\s+/).some(t => t.startsWith('cc-'));
    } catch (e) { return false; }
  }
  function collectFormControls(form) {
    const seen = new _Set();
    const out = [];
    const add = (el) => {
      if (!el || el.nodeType !== 1 || seen.has(el)) return;
      seen.add(el);
      out.push(el);
    };
    try {
      if (form.elements) {
        for (let i = 0; i < form.elements.length && i < 200; i++) add(form.elements[i]);
      }
    } catch (e) {}
    walkElements(form, (node) => {
      const t = node.tagName;
      if (t === 'INPUT' || t === 'TEXTAREA' || t === 'SELECT' || node.isContentEditable) add(node);
    });
    return out;
  }
  function formFacts(form, activator) {
    let method = '';
    try {
      method = clean((activator && activator.getAttribute && activator.getAttribute('formmethod'))
        || (form.getAttribute && form.getAttribute('method'))
        || form.method || 'get').toLowerCase();
    } catch (e) { method = 'get'; }
    if (method !== 'post' && method !== 'dialog') method = 'get';

    let actionHost = '';
    try {
      const raw = (activator && activator.getAttribute && activator.getAttribute('formaction'))
        || (form.getAttribute && form.getAttribute('action')) || '';
      const base = (form.ownerDocument && form.ownerDocument.baseURI) || location.href;
      const u = new URL(raw || base, base);
      if (u.protocol === 'http:' || u.protocol === 'https:') {
        actionHost = (u.hostname || '').toLowerCase();
      }
    } catch (e) {}

    let hasPassword = false;
    let hasCard = false;
    let hasTextFields = false;
    let textFieldCount = 0;
    let searchFieldCount = 0;
    const controls = collectFormControls(form);
    for (const c of controls) {
      if (isSecret(c)) hasPassword = true;
      if (hasCardAutocomplete(c)) hasCard = true;
      const t = c.tagName;
      if (t === 'TEXTAREA' || c.isContentEditable) {
        hasTextFields = true;
        textFieldCount++;
      } else if (t === 'INPUT') {
        const it = (c.type || 'text').toLowerCase();
        if (it !== 'hidden' && it !== 'submit' && it !== 'button' && it !== 'reset'
          && it !== 'image' && it !== 'checkbox' && it !== 'radio' && it !== 'file') {
          hasTextFields = true;
          textFieldCount++;
          const r = (c.getAttribute && clean(c.getAttribute('role')).toLowerCase()) || '';
          const nm = (c.getAttribute && clean(c.getAttribute('name')).toLowerCase()) || '';
          if (it === 'search' || r === 'searchbox' || nm === 'q' || nm === 'query' || nm === 'search' || nm === 's') {
            searchFieldCount++;
          }
        }
      }
    }
    let isSearch = false;
    if (!hasPassword && !hasCard) {
      const fRole = (form.getAttribute && clean(form.getAttribute('role')).toLowerCase()) || '';
      const inSearch = !!(form.closest && form.closest('[role="search"], search'));
      if (fRole === 'search' || inSearch) {
        isSearch = true;
      } else if (searchFieldCount > 0 && textFieldCount === searchFieldCount) {
        isSearch = true;
      }
    }
    return {
      form_method: method,
      form_action_host: actionHost,
      form_is_search: isSearch,
      form_has_password: hasPassword,
      form_has_card: hasCard,
      form_has_text_fields: hasTextFields,
    };
  }
  function computeActionFacts(el) {
    const act = actionTarget(el);
    let tag = _str(act && act.tagName ? act.tagName : '').toLowerCase();
    let inputType = tag === 'input' ? _str(act.type || 'text').toLowerCase() : '';
    let role = _str(roleFor(act) || '').toLowerCase();
    let names = actionNamesFor(act, role);
    let name = names.name;
    let visibleName = names.visible_name;
    let activator = act;
    let isFilePicker = tag === 'input' && inputType === 'file';
    let submitsForm = isSubmitControl(act);
    if (tag === 'label') {
      const ctrl = labelControl(act);
      if (ctrl) {
        activator = ctrl;
        const ctrlRole = _str(roleFor(ctrl) || '').toLowerCase();
        const ctrlNames = actionNamesFor(ctrl, ctrlRole);
        if (ctrl.tagName === 'INPUT' && (ctrl.type || '').toLowerCase() === 'file') {
          isFilePicker = true;
        }
        if (isSubmitControl(ctrl)) {
          submitsForm = true;
        }
        // A label activating a button or button-like input inherits the control's facts and keeps both names.
        if (isButtonLikeControl(ctrl)) {
          tag = _str(ctrl.tagName || '').toLowerCase();
          inputType = tag === 'input' ? _str(ctrl.type || 'text').toLowerCase() : '';
          role = ctrlRole;
          isFilePicker = false;
          name = joinActionParts([name, ctrlNames.name]);
          if (!visibleName) visibleName = ctrlNames.visible_name;
        } else {
          if (!name) name = ctrlNames.name;
          if (!visibleName) visibleName = ctrlNames.visible_name;
        }
      }
    }
    let isHttpLink = false;
    if (tag === 'a' && !submitsForm && role !== 'button' && act.hasAttribute && act.hasAttribute('href')) {
      const rawHref = (act.getAttribute('href') || '').trim();
      if (rawHref && !rawHref.startsWith('#') && !/^javascript:/i.test(rawHref)) {
        try {
          const base = (act.ownerDocument && act.ownerDocument.baseURI) || location.href;
          const proto = new URL(rawHref, base).protocol;
          if (proto === 'http:' || proto === 'https:') isHttpLink = true;
        } catch (e) {}
      }
    }
    const multiline = tag === 'textarea' || !!(act && act.isContentEditable);
    const base = {
      tag,
      input_type: inputType,
      role,
      name,
      visible_name: visibleName,
      is_http_link: isHttpLink,
      is_file_picker: isFilePicker,
      submits_form: submitsForm,
      form_method: '',
      form_action_host: '',
      form_is_search: false,
      form_has_password: false,
      form_has_card: false,
      form_has_text_fields: false,
      multiline,
    };
    if (submitsForm) {
      const form = formOf(activator);
      if (form) {
        const ff = formFacts(form, activator);
        base.form_method = ff.form_method;
        base.form_action_host = ff.form_action_host;
        base.form_is_search = ff.form_is_search;
        base.form_has_password = ff.form_has_password;
        base.form_has_card = ff.form_has_card;
        base.form_has_text_fields = ff.form_has_text_fields;
      }
    }
    return base;
  }
  function isTypedFieldFacts(f) {
    if (!f || f.role === 'button' || f.tag === 'button') return false;
    if (f.tag === 'textarea') return true;
    if (f.tag === 'input') {
      return !BUTTON_INPUT_TYPES.has(f.input_type)
        && f.input_type !== 'checkbox'
        && f.input_type !== 'radio'
        && f.input_type !== 'file';
    }
    return !!f.multiline;
  }
  function factsEqual(a, b) {
    if (!a || !b) return false;
    // Placeholder-only updates on a typed field change visible_name while name stays empty.
    const ignorePlaceholderOnly = isTypedFieldFacts(a) && isTypedFieldFacts(b) && a.name === '' && b.name === '';
    return a.tag === b.tag
      && a.input_type === b.input_type
      && a.role === b.role
      && a.name === b.name
      && (ignorePlaceholderOnly || (a.visible_name || '') === (b.visible_name || ''))
      && !!a.is_http_link === !!b.is_http_link
      && !!a.is_file_picker === !!b.is_file_picker
      && !!a.submits_form === !!b.submits_form
      && a.form_method === b.form_method
      && a.form_action_host === b.form_action_host
      && !!a.form_is_search === !!b.form_is_search
      && !!a.form_has_password === !!b.form_has_password
      && !!a.form_has_card === !!b.form_has_card
      && !!a.form_has_text_fields === !!b.form_has_text_fields
      && !!a.multiline === !!b.multiline;
  }
  const GUARD_EVENTS = ['pointerdown', 'pointerup', 'mousedown', 'mouseup', 'click', 'keydown', 'beforeinput'];
  function sameOriginAncestorWindows(startWin) {
    const wins = [];
    const seen = new _Set();
    let cur = startWin || window;
    for (let depth = 0; depth < 24 && cur && !seen.has(cur); depth++) {
      seen.add(cur);
      wins.push(cur);
      let parent = null;
      try {
        if (cur.parent && cur.parent !== cur) {
          void cur.parent.document;
          parent = cur.parent;
        }
      } catch (e) { parent = null; }
      cur = parent;
    }
    return wins;
  }
  function toTopViewportCoords(evWin, clientX, clientY) {
    let x = clientX, y = clientY;
    let cur = evWin || window;
    for (let depth = 0; depth < 24 && cur; depth++) {
      let frame = null;
      try { frame = cur.frameElement; } catch (e) { break; }
      if (!frame) break;
      const pr = rectOf(frame);
      let padL = 0, padT = 0;
      try {
        const cs = styleOf(frame);
        padL = parseFloat(cs.paddingLeft) || 0;
        padT = parseFloat(cs.paddingTop) || 0;
      } catch (e) {}
      x += pr.x + (frame.clientLeft || 0) + padL;
      y += pr.y + (frame.clientTop || 0) + padT;
      let parentWin = null;
      try { parentWin = frame.ownerDocument && frame.ownerDocument.defaultView; } catch (e) { break; }
      if (!parentWin || parentWin === cur) break;
      cur = parentWin;
    }
    return { x, y };
  }
  function disarmTrustedGuard() {
    const g = trustedGuard;
    if (!g) return false;
    trustedGuard = null;
    try { if (g.timer != null && typeof clearTimeout === 'function') clearTimeout(g.timer); } catch (e) {}
    return !!g.blocked;
  }
  function onTrustedGuardEvent(e) {
    const g = trustedGuard;
    if (!g) return;
    if (Date.now() - g.armedAt >= 1000) {
      disarmTrustedGuard();
      return;
    }
    if (!e || !e.isTrusted) return;
    const t = e.type;
    const isMouse = t === 'pointerdown' || t === 'pointerup' || t === 'mousedown' || t === 'mouseup' || t === 'click';
    const isKey = t === 'keydown' || t === 'beforeinput';
    if (!isMouse && !isKey) return;
    let realTarget = null;
    try {
      const path = (nativeComposedPath && nativeComposedPath.call(e)) || (e.composedPath && e.composedPath());
      if (path && path.length) realTarget = path[0];
    } catch (err) {}
    if (!realTarget) realTarget = e.target || null;
    if (realTarget && realTarget.nodeType === 3) realTarget = realTarget.parentElement || null;
    if (isMouse) {
      if (g.mode !== 'click') return;
      const ex = typeof e.clientX === 'number' ? e.clientX : NaN;
      const ey = typeof e.clientY === 'number' ? e.clientY : NaN;
      if (Number.isNaN(ex) || Number.isNaN(ey)) return;
      // Compare top-level viewport coordinates against the posted point so a shifted frame cannot leave the box.
      const evWin = e.view
        || (realTarget && realTarget.ownerDocument && realTarget.ownerDocument.defaultView)
        || (e.currentTarget && e.currentTarget.document ? e.currentTarget : window);
      const topPt = toTopViewportCoords(evWin, ex, ey);
      if (Math.abs(topPt.x - g.x) > 2 || Math.abs(topPt.y - g.y) > 2) return;
    } else if (isKey) {
      if (g.mode !== 'type') return;
    }
    let ok = false;
    if (realTarget && realTarget.nodeType === 1 && g.targetEl && g.targetEl.isConnected) {
      const hitAct = actionTarget(realTarget);
      const gCtrl = g.targetEl.tagName === 'LABEL' ? labelControl(g.targetEl) : null;
      const isOwnLabelControl = !!gCtrl && (realTarget === gCtrl || hitAct === gCtrl);
      const isInsideEditable = g.mode === 'type' && !!g.targetEl.isContentEditable && g.targetEl.contains(realTarget);
      if (isOwnLabelControl || isInsideEditable) {
        if (factsEqual(computeActionFacts(g.targetEl), g.expected)) ok = true;
      } else {
        const sameTarget = hitAct === g.actionEl || realTarget === g.targetEl;
        if (sameTarget && factsEqual(computeActionFacts(realTarget), g.expected)) {
          ok = true;
        }
      }
    }
    if (!ok) {
      g.blocked = true;
      try { if (nativePreventDefault) nativePreventDefault.call(e); else if (e.preventDefault) e.preventDefault(); } catch (err) {}
      try { if (nativeStopImmediatePropagation) nativeStopImmediatePropagation.call(e); else if (e.stopImmediatePropagation) e.stopImmediatePropagation(); } catch (err) {}
    } else if (t === 'click') {
      g.clicked = true;
    }
  }
  function installTrustedGuard(win) {
    for (const w of sameOriginAncestorWindows(win)) {
      if (!w || guardedWindows.has(w) || typeof w.addEventListener !== 'function') continue;
      guardedWindows.add(w);
      for (const evType of GUARD_EVENTS) {
        try { w.addEventListener(evType, onTrustedGuardEvent, true); } catch (e) {}
      }
    }
  }
  function armTrustedGuard(mode, el, expected, topX, topY) {
    disarmTrustedGuard();
    const exp = (expected !== undefined && expected !== null) ? expected : computeActionFacts(el);
    const view = (el && el.ownerDocument && el.ownerDocument.defaultView) || window;
    installTrustedGuard(view);
    installTrustedGuard(window);
    const g = {
      mode,
      targetEl: el,
      actionEl: actionTarget(el),
      expected: exp,
      x: topX,
      y: topY,
      blocked: false,
      clicked: false,
      armedAt: Date.now(),
      timer: null,
    };
    try {
      if (typeof setTimeout === 'function') {
        g.timer = setTimeout(() => { if (trustedGuard === g) trustedGuard = null; }, 1000);
      }
    } catch (e) {}
    trustedGuard = g;
  }
  function disarmTrusted() {
    try {
      const blocked = disarmTrustedGuard();
      return { ok: true, value: { blocked } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  // Re-check facts (and hit test for trusted verbs) after nativeFocus to close focus-handler TOCTOU.
  function recheckAfterFocus(el, expected, opts) {
    if (!el || !el.isConnected) return 'action_changed';
    if (expected !== undefined && expected !== null && !factsEqual(computeActionFacts(el), expected)) {
      return 'action_changed';
    }
    if (opts && opts.checkHit === false) return { err: null };
    const p2 = prepare(el);
    if (p2.err) return 'action_changed';
    const hit2 = verifyHitTarget(el, p2, expected, opts);
    if (hit2.err) return 'action_changed';
    return p2;
  }
  function actionFacts(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      return { ok: true, value: computeActionFacts(el) };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  function prepareTrusted(ref, expected) {
    try {
      disarmTrustedGuard();
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const checkExp = (expected !== undefined && expected !== null) ? expected : computeActionFacts(el);
      if (expected !== undefined && expected !== null) {
        if (!factsEqual(computeActionFacts(el), expected)) return fail('action_changed');
      }
      const p = prepare(el);
      if (p.err) return fail(p.err);
      const hitCheck = verifyHitTarget(el, p, checkExp);
      if (hitCheck.err) return fail(hitCheck.err);
      highlight(el);
      try { nativeFocus.call(el); } catch (e) {}
      const p2 = recheckAfterFocus(el, checkExp);
      if (typeof p2 === 'string') return fail(p2);
      const tag = _str(el.tagName || '').toLowerCase();
      if (tag !== 'select' && !p2.inSelect) {
        armTrustedGuard('click', el, checkExp, p2.x, p2.y);
      }
      return { ok: true, value: { x: p2.x, y: p2.y, tag, in_select: !!p2.inSelect } };
    } catch (e) { disarmTrustedGuard(); return fail(_str(e && e.message ? e.message : e)); }
  }
  function armTrusted(ref, expected) {
    try {
      const el = resolve(ref);
      if (!el) { disarmTrustedGuard(); return fail('stale_ref'); }
      if (trustedGuard && trustedGuard.blocked) {
        disarmTrustedGuard();
        return fail('action_changed');
      }
      const checkExp = (expected !== undefined && expected !== null)
        ? expected
        : (trustedGuard && trustedGuard.targetEl === el && trustedGuard.expected)
          ? trustedGuard.expected
          : computeActionFacts(el);
      // Repeat the facts and hit check last before the host posts the click.
      if (!factsEqual(computeActionFacts(el), checkExp)) {
        disarmTrustedGuard();
        return fail('action_changed');
      }
      const p = prepare(el);
      if (p.err) { disarmTrustedGuard(); return fail('action_changed'); }
      const hitCheck = verifyHitTarget(el, p, checkExp);
      if (hitCheck.err) { disarmTrustedGuard(); return fail('action_changed'); }
      const tag = _str(el.tagName || '').toLowerCase();
      if (tag !== 'select' && !p.inSelect) {
        armTrustedGuard('click', el, checkExp, p.x, p.y);
      }
      trustedHitRec = null;
      if (!armedTrusted.has(el)) {
        armedTrusted.add(el);
        for (const t of ['mousedown', 'click']) {
          el.addEventListener(t, (e) => {
            if (!trustedHitRec) {
              trustedHitRec = { type: t, isTrusted: !!e.isTrusted, x: e.clientX, y: e.clientY };
            }
          }, true);
        }
      }
      return { ok: true, value: { armed: true, x: p.x, y: p.y } };
    } catch (e) { disarmTrustedGuard(); return fail(_str(e && e.message ? e.message : e)); }
  }
  function trustedHit() {
    try {
      const h = trustedHitRec || null;
      const blocked = !!(trustedGuard && trustedGuard.blocked);
      // The mousedown lands first: `done` stays false until the click itself passed the guard.
      const done = !!h && (!trustedGuard || trustedGuard.clicked);
      return { ok: true, value: h ? { hit: true, done, type: h.type, isTrusted: h.isTrusted, x: h.x, y: h.y, blocked } : { hit: false, done, blocked } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  function focusTrusted(ref, expected) {
    try {
      disarmTrustedGuard();
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const checkExp = (expected !== undefined && expected !== null) ? expected : computeActionFacts(el);
      if (expected !== undefined && expected !== null) {
        if (!factsEqual(computeActionFacts(el), expected)) return fail('action_changed');
      }
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      if ((tag === 'INPUT' && BUTTON_INPUT_TYPES.has(type)) || isRoleButton(el)) return fail('not_actionable:unsupported');
      const editable = !!el.isContentEditable;
      const isText = (tag === 'INPUT' && type !== 'checkbox' && type !== 'radio' && type !== 'file' && !BUTTON_INPUT_TYPES.has(type)) || tag === 'TEXTAREA';
      if (!isText && !editable) return fail('not_actionable:unsupported');
      const p = prepare(el);
      if (p.err) return fail(p.err);
      highlight(el);
      const preValue = valueOf(el);
      try { nativeFocus.call(el); } catch (e) {}
      const p2 = recheckAfterFocus(el, checkExp, { forFill: true });
      if (typeof p2 === 'string') return fail(p2);
      const type2 = (el.type || '').toLowerCase();
      if ((el.tagName === 'INPUT' && BUTTON_INPUT_TYPES.has(type2)) || isRoleButton(el)) return fail('action_changed');
      try {
        if (isText && typeof el.setSelectionRange === 'function') {
          el.setSelectionRange(0, _str(el.value == null ? '' : el.value).length);
        } else if (editable) {
          const sel = el.ownerDocument.defaultView.getSelection();
          const range = el.ownerDocument.createRange();
          range.selectNodeContents(el);
          sel.removeAllRanges(); sel.addRange(range);
        }
      } catch (e) {}
      armEvidence(el, true, preValue);
      armTrustedGuard('type', el, checkExp, p2.x, p2.y);
      return { ok: true, value: { x: p2.x, y: p2.y, multiline: tag === 'TEXTAREA' || editable, preValue } };
    } catch (e) { disarmTrustedGuard(); return fail(_str(e && e.message ? e.message : e)); }
  }
  function click(ref, expected) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const checkExp = (expected !== undefined && expected !== null) ? expected : computeActionFacts(el);
      if (expected !== undefined && expected !== null) {
        if (!factsEqual(computeActionFacts(el), expected)) return fail('action_changed');
      }
      const p = prepare(el);
      if (p.err) return fail(p.err);
      highlight(el);
      try { nativeFocus.call(el); } catch (e) {}
      const p2 = recheckAfterFocus(el, checkExp, { checkHit: false });
      if (typeof p2 === 'string') return fail(p2);
      armEvidence(el, true);
      const r = rectOf(el);
      const cx = r.x + r.width / 2, cy = r.y + r.height / 2;
      const view = el.ownerDocument.defaultView || window;
      const mk = (t, Ctor) => new (Ctor || view.MouseEvent)(t, { bubbles: true, cancelable: true, clientX: cx, clientY: cy, button: 0, view });
      for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
        // Dispatch directly (never el.click(), which page script can
        // patch on the prototype in a shared-prototype world).
        el.dispatchEvent(mk(t, t.startsWith('pointer') ? (view.PointerEvent || view.MouseEvent) : view.MouseEvent));
      }
      return { ok: true, value: { clicked: true } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  function fill(ref, value, expected) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      const checkExp = (expected !== undefined && expected !== null) ? expected : computeActionFacts(el);
      if (expected !== undefined && expected !== null) {
        if (!factsEqual(computeActionFacts(el), expected)) return fail('action_changed');
      }
      const tag = el.tagName;
      const type = (el.type || '').toLowerCase();
      if ((tag === 'INPUT' && BUTTON_INPUT_TYPES.has(type)) || isRoleButton(el)) return fail('not_actionable:unsupported');
      const supported = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio'))
        || tag === 'SELECT'
        || !!el.isContentEditable
        || tag === 'INPUT'
        || tag === 'TEXTAREA';
      if (!supported) return fail('not_actionable:unsupported');
      const p = prepare(el);
      if (p.err) return fail(p.err);
      highlight(el);
      try { nativeFocus.call(el); } catch (e) {}
      const p2 = recheckAfterFocus(el, checkExp, { checkHit: false });
      if (typeof p2 === 'string') return fail(p2);
      const type2 = (el.type || '').toLowerCase();
      if ((el.tagName === 'INPUT' && BUTTON_INPUT_TYPES.has(type2)) || isRoleButton(el)) return fail('action_changed');
      let readback;
      if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) {
        const want = value === 'true';
        armEvidence(el, true);
        if (!!el.checked !== want) nativeClick.call(el);
        readback = _str(!!el.checked);
      } else if (tag === 'SELECT') {
        armEvidence(el, true);
        el.value = value;
        if ('selectedIndex' in el && el.selectedIndex < 0) { /* no such option: readback mismatch decides */ }
        el.dispatchEvent(new Event('change', { bubbles: true }));
        el.dispatchEvent(new Event('input', { bubbles: true }));
        readback = el.value != null ? _str(el.value) : '';
      } else if (el.isContentEditable) {
        const baselineText = el.textContent || '';
        const sel = el.ownerDocument.defaultView.getSelection();
        const range = el.ownerDocument.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges(); sel.addRange(range);
        el.ownerDocument.execCommand('insertText', false, value);
        armEvidence(el, true, baselineText);
        readback = el.textContent || '';
      } else {
        armEvidence(el, true);
        const set = tag === 'TEXTAREA' ? nativeTextareaValueSet : nativeInputValueSet;
        if (set) set.call(el, value); else el.value = value;
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
        readback = el.value != null ? _str(el.value) : '';
      }
      const focused = el.ownerDocument.activeElement === el;
      const matches = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio'))
        ? readback === value
        : readback.trim() === _str(value).trim();
      return { ok: true, value: { readback, evidence: !!(focused && matches) } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }
  function readValue(ref) {
    try {
      const el = resolve(ref);
      if (!el) return fail('stale_ref');
      return { ok: true, value: { value: valueOf(el) } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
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
        const cs = styleOf(n);
        const scrollable = cs && (['auto', 'scroll'].includes(cs.overflowY) || ['auto', 'scroll'].includes(cs.overflowX));
        if (scrollable && (n.scrollHeight > n.clientHeight || n.scrollWidth > n.clientWidth)) {
          const cr = rectOf(n), er = rectOf(el);
          n.scrollTop += (er.y - cr.y) - (n.clientHeight - er.height) / 2;
          n.scrollLeft += (er.x) - cr.x - (n.clientWidth - er.width) / 2;
          return { ok: true, value: { scroll_top: n.scrollTop, scroll_left: n.scrollLeft } };
        }
      }
      return { ok: true, value: pagePos() };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }

  const TEXT_SKIP = new _Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'SVG', 'INPUT', 'TEXTAREA', 'SELECT']);
  const TEXT_BLOCK = new _Set(['P', 'DIV', 'LI', 'UL', 'OL', 'SECTION', 'ARTICLE', 'HEADER', 'FOOTER', 'MAIN', 'NAV', 'TABLE', 'TR', 'BLOCKQUOTE', 'PRE', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6']);
  function walkText(node, emitText, emitBreak, seen, budget) {
    if (!node || (budget && budget.n-- <= 0)) return;
    if (node.nodeType === 3) {
      if (seen.has(node)) return;
      seen.add(node);
      emitText(_str(node.textContent || ''));
      return;
    }
    if (node.nodeType === 9 || node.nodeType === 11) {
      for (const child of node.childNodes) walkText(child, emitText, emitBreak, seen, budget);
      return;
    }
    if (node.nodeType !== 1 || seen.has(node)) return;
    seen.add(node);
    const tag = _str(node.tagName || '').toUpperCase();
    if (TEXT_SKIP.has(tag)) return;
    // Secret-marked editable hosts never contribute text to extract.
    if (secretAutocomplete(node)) return;
    try { if (node.getAttribute && node.getAttribute('data-lume-secret') != null) return; } catch (e) {}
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
      const cs = styleOf(node);
      if (cs && (cs.display === 'none' || cs.visibility === 'hidden')) return;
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
      walkText(document.body, (t) => parts.push(t), () => parts.push(' '), new _Set(), { n: 200000 });
    }
    return parts.join(' ').replace(/[ \t\n\r\f\v]+/g, ' ');
  }

  function probe(cond) {
    try {
      const kind = cond && cond.kind;
      if (kind === 'ref_present') {
        const known = refs.has(cond.value);
        const el = known ? refs.get(cond.value) : null;
        return { ok: true, value: { present: !!(el && el.isConnected), known } };
      }
      if (kind === 'text_present') {
        const needle = _str(cond.value == null ? '' : cond.value);
        if (!needle) return { ok: true, value: { present: false, known: true } };
        const hay = visibleTextCollapsed();
        return { ok: true, value: { present: hay.includes(needle), known: true } };
      }
      if (kind === 'loaded') {
        return { ok: true, value: { present: document.readyState === 'complete', known: true } };
      }
      return fail('not_actionable:unsupported-condition');
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }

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
        if (v) meta[key] = capCP(v, 500).text;
      }
      const jsonLd = [];
      let ldChars = 0;
      const scripts = document.querySelectorAll('script[type="application/ld+json"]');
      for (const s of scripts) {
        const raw = s.textContent || '';
        // First-entry cap: an oversized first block is dropped, never
        // shipped unbounded (host re-enforces).
        if (jsonLd.length === 0 && raw.length > 10000) { ldChars += raw.length; continue; }
        ldChars += raw.length;
        if (ldChars > 50000) break;
        try { jsonLd.push(JSON.parse(raw)); } catch (e) { /* failures skipped */ }
      }
      let out = '';
      if (document.body) {
        walkText(
          document.body,
          (t) => { out += t.replace(/[ \t\r\n\f\v]+/g, ' '); },
          () => { out += '\n'; },
          new _Set(),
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
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }

  // YouTube transcript, read through the page's own "Show transcript"
  // button. The host polls this while `state` is "pending". One record
  // per video: YouTube swaps videos without a new document.
  let video = null;
  function transcriptRows() {
    return [...document.querySelectorAll('transcript-segment-view-model, ytd-transcript-segment-renderer')];
  }
  function transcriptText(rows) {
    let out = '', lineStart = 0;
    for (const row of rows) {
      const timeEl = row.querySelector('.ytwTranscriptSegmentViewModelTimestamp, .segment-timestamp');
      const textEl = row.querySelector('span[role="text"], .segment-text');
      const text = _str(textEl ? textEl.textContent : '').replace(/\s+/g, ' ').trim();
      if (!text) continue;
      const time = _str(timeEl ? timeEl.textContent : '').trim();
      const secs = time.split(':').reduce((total, part) => total * 60 + (+part || 0), 0);
      // One time mark per half minute keeps long videos short.
      if (!out || secs - lineStart >= 30) {
        out += (out ? '\n' : '') + (time ? '[' + time + '] ' : '') + text;
        lineStart = secs;
      } else out += ' ' + text;
    }
    return out;
  }
  function transcript() {
    try {
      const id = location.pathname === '/watch' && document.querySelector('ytd-app')
        ? new URLSearchParams(location.search).get('v') : null;
      if (!id) return { ok: true, value: { state: 'none' } };
      const now = Date.now();
      if (!video || video.id !== id) video = { id, since: now, before: '', opened: false, last: '', text: '' };
      const v = video;
      if (v.text) return { ok: true, value: { state: 'ready', text: v.text } };
      const shown = transcriptRows().filter((row) => row.getClientRects().length > 0);
      const text = transcriptText(shown);
      // Unchanged since the last poll: the list is complete. Equal to what
      // the page held before the click: it may be the previous video's.
      if (text && text === v.last && text !== v.before) {
        v.text = text;
        if (v.opened) {
          const panel = shown[0].closest('ytd-engagement-panel-section-list-renderer');
          const close = panel && panel.querySelector('#visibility-button button');
          if (close) close.click();
        }
        return { ok: true, value: { state: 'ready', text } };
      }
      v.last = text;
      if (!text && !v.opened) {
        const buttons = [...document.querySelectorAll('ytd-video-description-transcript-section-renderer button')];
        const button = buttons.find((b) => b.getClientRects().length > 0) || buttons[0];
        if (button) {
          v.before = transcriptText(transcriptRows());
          v.opened = true;
          v.since = now;
          button.click();
        }
      }
      return { ok: true, value: { state: now - v.since > (v.opened ? 8000 : 4000) ? 'none' : 'pending' } };
    } catch (e) { return fail(_str(e && e.message ? e.message : e)); }
  }

  function snapshot() {
    try {
      const visible = [], offViewport = [], unseen = [];
      let valueTruncated = 0;
      function visit(el, view) {
        const tag = el.tagName;
        if (tag === 'CANVAS') {
          const r = rectOf(el);
          if (r.width > 0 && r.height > 0) unseen.push({ kind: 'canvas', rect: r });
        }
        // Closed-shadow hint from the page-world recorder (DOM
        // attribute). Untrusted: it can only ADD an unseen entry,
        // bounded by UNSEEN_CAP below and again host-side.
        try {
          if (el.getAttribute && el.getAttribute('data-lume-closed-shadow') != null) {
            unseen.push({ kind: 'closed_shadow_root', host: capCP(hostDesc(el), NAME_CAP).text });
          }
        } catch (e) {}
        if (tag === 'IFRAME') {
          let doc = null, xorigin = false;
          try { doc = el.contentDocument; } catch (e) { xorigin = true; }
          if (!xorigin && !doc && el.src && !el.src.startsWith('about:') && !el.src.startsWith('data:')) xorigin = true;
          if (xorigin) {
            unseen.push({ kind: 'cross_origin_iframe', src: capCP(el.src || '', 500).text, rect: rectOf(el) });
          } else if (doc && doc.documentElement) {
            visit(doc.documentElement, doc.defaultView || view);
          }
          return;
        }
        if (tag === 'FRAME') return;
        const role = roleFor(el);
        if (role && isVisible(el, view)) {
          let active = false;
          try {
            const root = el.getRootNode ? el.getRootNode() : null;
            active = (root && root.activeElement === el) || el.ownerDocument.activeElement === el;
          } catch (e) {}
          const secret = isSecret(el);
          const nv = nodeValue(el);
          if (nv.truncated) valueTruncated++;
          let nm = nameFor(el, role);
          // A secret's own value must never ride along as its name.
          if (secret) {
            try {
              const v = el.value;
              if (v && nm && nm.indexOf(_str(v)) >= 0) nm = '';
            } catch (e) {}
          }
          const node = {
            role, name: nm, value: secret ? null : nv.value,
            disabled: !!(el.disabled || (el.getAttribute && el.getAttribute('aria-disabled') === 'true')),
            checked: !!(el.checked || (el.getAttribute && el.getAttribute('aria-checked') === 'true')),
            expanded: !!(el.getAttribute && el.getAttribute('aria-expanded') === 'true'),
            selected: !!(el.selected || (el.getAttribute && el.getAttribute('aria-selected') === 'true')),
            focused: active,
          };
          if (secret) node.secret = true;
          if (tag === 'INPUT') node.input_type = (el.type || 'text').toLowerCase();
          if (inViewport(el, view)) visible.push([el, node]); else offViewport.push([el, node]);
        }
        let sr = null;
        try { sr = el.shadowRoot; } catch (e) {}
        if (sr) {
          observeRoot(sr);
          for (const child of sr.children) visit(child, view);
        }
        for (const child of el.children) visit(child, view);
      }
      visit(document.documentElement, window);
      const ordered = visible.concat(offViewport);
      const kept = ordered.slice(0, CAP);
      const newRefs = new _Map();
      const nodes = kept.map((pair, i) => {
        const ref = 'e' + (i + 1);
        newRefs.set(ref, pair[0]);
        pair[1].ref_id = ref;
        return pair[1];
      });
      refs = newRefs; // replaced wholesale every snapshot (D-01)
      let omitted = ordered.length - kept.length + valueTruncated;
      let unseenKept = unseen;
      if (unseen.length > UNSEEN_CAP) {
        omitted += unseen.length - UNSEEN_CAP;
        unseenKept = unseen.slice(0, UNSEEN_CAP);
      }
      return {
        ok: true,
        value: {
          nodes,
          truncated: omitted > 0 ? { omitted, hint: 'scroll or scope' } : null,
          unseen: unseenKept,
        },
      };
    } catch (e) {
      return { ok: false, error: _str(e && e.message ? e.message : e) };
    }
  }

  trackSecrets();
  installTrustedGuard(window);
  const api = Object.freeze({ snapshot, actionFacts, click, fill, readValue, prepareTrusted, armTrusted, trustedHit, disarmTrusted, focusTrusted, scroll, evidence, probe, extract, transcript });
  try {
    Object.defineProperty(window, '__lume_page_driver', { value: api, writable: false, configurable: false, enumerable: true });
  } catch (e) {
    window.__lume_page_driver = api;
  }
})();
