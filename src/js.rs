//! Self-contained JavaScript runtime installed once per document (`window.__tabfs`) so V8/SpiderMonkey
//! JIT-compiles the walkers once and repeated calls transfer ~25 bytes instead of 6.5 KB.
//! Eliminates O(N) `getComputedStyle` and `innerText` layout-thrash across non-interactive DOM nodes
//! while preserving full light DOM, open Shadow DOM, and same-origin iframe coverage.

pub const TABFS_RUNTIME_JS: &str = r#"(() => {
  if (window.__tabfs && window.__tabfs.v === 4) return 'ok';

  const INTERACTIVE_TAGS = new Set([
    'A', 'BUTTON', 'INPUT', 'TEXTAREA', 'SELECT', 'SUMMARY', 'OPTION'
  ]);
  const INTERACTIVE_ROLES = new Set([
    'button', 'link', 'textbox', 'searchbox', 'combobox', 'listbox', 'option',
    'checkbox', 'radio', 'switch', 'tab', 'menuitem', 'menuitemcheckbox',
    'menuitemradio', 'slider', 'spinbutton', 'treeitem'
  ]);
  const SKIP_TAGS = new Set([
    'SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'META', 'LINK', 'HEAD'
  ]);
  const MD_SKIP = new Set([
    'SCRIPT', 'STYLE', 'NOSCRIPT', 'SVG', 'CANVAS', 'TEMPLATE', 'IFRAME', 'HEAD', 'META', 'LINK'
  ]);
  const MD_BLOCK = new Set([
    'P', 'DIV', 'SECTION', 'ARTICLE', 'MAIN', 'HEADER', 'FOOTER', 'NAV',
    'ASIDE', 'BLOCKQUOTE', 'PRE', 'TABLE', 'TR', 'HR'
  ]);

  function cleanText(s, limit) {
    if (!s) return '';
    const str = String(s).trim();
    if (!str) return '';
    const max = limit || 120;
    // Fast path: skip regex when string has no newlines, tabs, or double spaces
    if (str.indexOf('\n') === -1 && str.indexOf('\t') === -1 && str.indexOf('  ') === -1) {
      return str.length > max ? str.slice(0, max) : str;
    }
    return str.replace(/\s+/g, ' ').slice(0, max);
  }

  function isInteractiveFast(el) {
    const tag = el.tagName;
    if (tag === 'INPUT') {
      return (el.type || '').toLowerCase() !== 'hidden';
    }
    if (INTERACTIVE_TAGS.has(tag)) {
      if (tag === 'A' && !el.hasAttribute('href') && !el.onclick && !el.getAttribute('role')) {
        return false;
      }
      return true;
    }
    const role = el.getAttribute('role');
    if (role && INTERACTIVE_ROLES.has(role.trim().toLowerCase())) return true;
    if (el.isContentEditable) return true;
    if (el.hasAttribute('onclick') || el.hasAttribute('data-action')) return true;
    const tabIdx = el.getAttribute('tabindex');
    if (tabIdx !== null && tabIdx !== '-1') return true;
    if (el.style && el.style.cursor === 'pointer') return true;
    return false;
  }

  const INTERACTIVE_SEL =
    'a[href],button,input:not([type="hidden"]),textarea,select,summary,[role],[tabindex]:not([tabindex="-1"]),[contenteditable]:not([contenteditable="false"]),[onclick],[data-action]';

  function isVisibleFast(el, win) {
    if (el.hidden || el.getAttribute('aria-hidden') === 'true') return null;
    const st = el.style;
    if (st && (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0')) return null;
    // Fast path: non-null offsetParent proves ancestor chain is not display:none without style recalc
    if (el.offsetParent === null && el.tagName !== 'BODY' && el.tagName !== 'HTML') {
      if (typeof el.checkVisibility === 'function') {
        if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return null;
      } else {
        const cs = win.getComputedStyle(el);
        if (!cs || cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) return null;
      }
    }
    const r = el.getBoundingClientRect();
    return (r.width >= 1 && r.height >= 1) ? r : null;
  }

  function inferRole(el) {
    const explicit = el.getAttribute('role');
    if (explicit) {
      const t = explicit.trim().toLowerCase();
      if (t) return t;
    }
    const tag = el.tagName;
    if (tag === 'A') return 'link';
    if (tag === 'BUTTON' || tag === 'SUMMARY') return 'button';
    if (tag === 'TEXTAREA') return 'textarea';
    if (tag === 'SELECT') return 'select';
    if (tag === 'INPUT') {
      const t = (el.type || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
      if (t === 'range') return 'slider';
      return 'input';
    }
    if (el.isContentEditable) return 'textbox';
    return 'button';
  }

  function getLabel(el, doc, getLabelMap) {
    const aria = el.getAttribute('aria-label');
    if (aria) return cleanText(aria, 100);
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy && doc && doc.getElementById) {
      const parts = labelledBy.split(/\s+/).map(id => {
        const ref = doc.getElementById(id);
        return ref ? cleanText(ref.textContent, 80) : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ');
    }
    if (el.id && getLabelMap) {
      const lmap = getLabelMap();
      const lbl = lmap && lmap.get(el.id);
      if (lbl) return lbl;
    }
    const tag = el.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') {
      const parentLabel = el.closest && el.closest('label');
      if (parentLabel) {
        const t = cleanText(parentLabel.textContent, 100);
        if (t) return t;
      }
      if (el.placeholder) return cleanText(el.placeholder, 100);
      if (el.title) return cleanText(el.title, 100);
      if (tag === 'INPUT') {
        const tp = (el.type || '').toLowerCase();
        if (tp === 'submit' || tp === 'button' || tp === 'reset') {
          return cleanText(el.value || el.name || '', 100);
        }
        return cleanText(el.name || '', 100);
      }
      return cleanText(el.name || '', 100);
    }
    if (el.title) return cleanText(el.title, 100);
    if (el.alt) return cleanText(el.alt, 100);
    return cleanText(el.textContent || '', 100);
  }

  function a11y() {
    const refMap = Object.create(null);
    window.__tabfs_refs = refMap;
    const elements = [];
    let seq = 0;
    const MAX_ELEMENTS = 400;

    function pushElement(el, r, doc, getLabelMap, activeEl, rootActive, offX, offY, inShadow, frameLabel) {
      const tag = el.tagName;
      if (tag === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return;
      const roleAttr = el.getAttribute('role');
      if (!INTERACTIVE_TAGS.has(tag) && !(roleAttr && INTERACTIVE_ROLES.has(roleAttr.trim().toLowerCase())) && !el.isContentEditable && !el.hasAttribute('onclick') && !el.hasAttribute('data-action')) {
        const ti = el.getAttribute('tabindex');
        const hasCursor = el.style && el.style.cursor === 'pointer';
        if ((ti === null || ti === '-1') && !hasCursor) return;
      }
      seq += 1;
      const id = 'e' + seq;
      refMap[id] = el;
      const role = inferRole(el);
      const inputType = tag === 'INPUT' ? String(el.type || 'text').toLowerCase() : '';
      let value = '';
      if (tag === 'INPUT' && inputType !== 'checkbox' && inputType !== 'radio' && inputType !== 'button' && inputType !== 'submit') {
        value = inputType === 'password' ? (el.value ? '***' : '') : cleanText(el.value, 100);
      } else if (tag === 'TEXTAREA') {
        value = cleanText(el.value, 100);
      } else if (tag === 'SELECT') {
        const opt = el.options && el.options[el.selectedIndex];
        value = cleanText(opt ? opt.text : el.value, 80);
      } else if (el.isContentEditable) {
        value = cleanText(el.textContent, 100);
      }

      // Omit empty/default fields to cut JSON payload ~3.5x (serde #[serde(default)] fills them)
      const item = {
        ref: id,
        role,
        rect: {
          x: Math.round((offX + r.left) * 10) / 10,
          y: Math.round((offY + r.top) * 10) / 10,
          w: Math.round(r.width * 10) / 10,
          h: Math.round(r.height * 10) / 10
        }
      };
      const name = getLabel(el, doc, getLabelMap);
      if (name) item.name = name;
      if (inputType && inputType !== 'text') item.input_type = inputType;
      if (value) item.value = value;
      if (tag === 'A') {
        const href = el.getAttribute('href');
        if (href) item.href = href;
      }
      if (role === 'checkbox' || role === 'radio' || role === 'switch') {
        if (typeof el.checked === 'boolean') item.checked = el.checked;
        else if (el.hasAttribute('aria-checked')) item.checked = el.getAttribute('aria-checked') === 'true';
      }
      if (el.hasAttribute('aria-expanded')) {
        item.expanded = el.getAttribute('aria-expanded') === 'true';
      }
      if (el.disabled || el.getAttribute('aria-disabled') === 'true') item.disabled = true;
      if ((activeEl === el) || (rootActive === el)) item.focused = true;
      if (inShadow) item.shadow = true;
      if (frameLabel) item.frame = frameLabel;
      elements.push(item);
    }

    function collectRoot(root, win, doc, offX, offY, inShadow, frameLabel) {
      if (!root || elements.length >= MAX_ELEMENTS) return;
      const activeEl = doc && doc.activeElement;
      const rootActive = root.activeElement;
      // Lazily build <label for> lookup map ONCE per root instead of O(M*N) querySelector per ID'd element
      let labelMapBuilt = false;
      let labelMap = null;
      const getLabelMap = () => {
        if (!labelMapBuilt) {
          labelMapBuilt = true;
          if (doc && doc.querySelectorAll) {
            const labels = doc.querySelectorAll('label[for]');
            if (labels.length > 0) {
              labelMap = new Map();
              for (let j = 0; j < labels.length; j++) {
                const l = labels[j];
                const f = l.getAttribute('for');
                if (f) labelMap.set(f, cleanText(l.textContent, 100));
              }
            }
          }
        }
        return labelMap;
      };

      // Native C++ selector engine finds all interactive elements in one pass (skips thousands of divs/tds/spans)
      const matches = root.querySelectorAll(INTERACTIVE_SEL);
      for (let i = 0, len = matches.length; i < len && elements.length < MAX_ELEMENTS; i++) {
        const el = matches[i];
        const r = isVisibleFast(el, win);
        if (r) {
          pushElement(el, r, doc, getLabelMap, activeEl, rootActive, offX, offY, inShadow, frameLabel);
        }
      }

      if (elements.length >= MAX_ELEMENTS) return;

      // Discover open Shadow DOM roots and same-origin iframes
      const iframes = root.querySelectorAll('iframe');
      for (let i = 0; i < iframes.length && elements.length < MAX_ELEMENTS; i++) {
        const f = iframes[i];
        try {
          if (f.contentDocument && f.contentWindow) {
            const ir = isVisibleFast(f, win);
            if (ir) {
              const fName = f.id ? ('iframe#' + f.id) : (f.name ? ('iframe:' + f.name) : 'iframe');
              collectRoot(
                f.contentDocument.body || f.contentDocument.documentElement,
                f.contentWindow,
                f.contentDocument,
                offX + ir.left,
                offY + ir.top,
                inShadow,
                fName
              );
            }
          }
        } catch (_) {}
      }

      // Live HTMLCollection scan for open Shadow DOM roots (avoids Static NodeList allocation)
      const all = root.getElementsByTagName ? root.getElementsByTagName('*') : root.querySelectorAll('*');
      for (let i = 0, len = all.length; i < len && elements.length < MAX_ELEMENTS; i++) {
        const el = all[i];
        const sr = el.shadowRoot;
        if (sr) {
          collectRoot(sr, win, sr, offX, offY, true, frameLabel);
        }
      }
    }

    collectRoot(document.body || document.documentElement, window, document, 0, 0, false, '');

    return JSON.stringify({
      title: document.title || '',
      url: location.href || '',
      viewport_w: window.innerWidth || 0,
      viewport_h: window.innerHeight || 0,
      dpr: window.devicePixelRatio || 1,
      elements
    });
  }

  function dom() {
    const lines = [];
    if (document.title) {
      lines.push('# ' + document.title.trim());
      lines.push('');
    }
    const hasCheckVis = typeof HTMLElement !== 'undefined' && typeof HTMLElement.prototype.checkVisibility === 'function';

    function render(node, buf) {
      if (!node) return;
      const nt = node.nodeType;
      if (nt === 3) {
        const raw = node.nodeValue;
        if (raw && raw.trim()) buf.push(raw.replace(/\s+/g, ' '));
        return;
      }
      if (nt !== 1) return;
      const tag = node.tagName;
      if (MD_SKIP.has(tag) || node.hidden) return;
      if (node.style && (node.style.display === 'none' || node.style.visibility === 'hidden')) return;
      if (hasCheckVis && node.getAttribute('aria-hidden') === 'true') return;

      if (tag.length === 2 && tag[0] === 'H' && tag[1] >= '1' && tag[1] <= '6') {
        const level = tag.charCodeAt(1) - 48;
        const txt = (node.textContent || '').replace(/\s+/g, ' ').trim();
        if (txt) buf.push('\n' + '#'.repeat(level) + ' ' + txt + '\n\n');
        return;
      }
      if (tag === 'BR') { buf.push('\n'); return; }
      if (tag === 'HR') { buf.push('\n---\n\n'); return; }
      if (tag === 'PRE') {
        const txt = (node.textContent || '').trimEnd();
        if (txt) buf.push('\n```\n' + txt + '\n```\n\n');
        return;
      }
      if (tag === 'CODE' && (!node.parentElement || node.parentElement.tagName !== 'PRE')) {
        const txt = (node.textContent || '').trim();
        if (txt) buf.push('`' + txt + '`');
        return;
      }
      if (tag === 'A') {
        const txt = (node.textContent || '').replace(/\s+/g, ' ').trim();
        const href = node.getAttribute('href') || '';
        if (txt && href && !href.startsWith('javascript:')) {
          buf.push('[' + txt + '](' + href + ')');
        } else if (txt) {
          buf.push(txt);
        }
        return;
      }
      if (tag === 'LI') {
        const sub = [];
        for (let c = node.firstChild; c; c = c.nextSibling) render(c, sub);
        if (node.shadowRoot) {
          for (let c = node.shadowRoot.firstChild; c; c = c.nextSibling) render(c, sub);
        }
        const txt = sub.join('').replace(/\s+/g, ' ').trim();
        if (txt) buf.push('\n- ' + txt);
        return;
      }
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || tag === 'BUTTON') {
        const lbl = (node.getAttribute('aria-label') || node.placeholder || node.textContent || node.value || '').replace(/\s+/g, ' ').trim();
        if (lbl) buf.push(' [' + tag.toLowerCase() + ': ' + lbl + '] ');
        return;
      }

      const isBlock = MD_BLOCK.has(tag);
      if (isBlock) buf.push('\n');
      for (let c = node.firstChild; c; c = c.nextSibling) render(c, buf);
      if (node.shadowRoot) {
        for (let c = node.shadowRoot.firstChild; c; c = c.nextSibling) render(c, buf);
      }
      if (isBlock) buf.push('\n');
    }

    const buf = [];
    render(document.body || document.documentElement, buf);
    const body = buf.join('')
      .replace(/[ \t]+\n/g, '\n')
      .replace(/\n{3,}/g, '\n\n')
      .trim();
    lines.push(body);
    return lines.join('\n').trim() + '\n';
  }

  function deepQuery(root, sel) {
    try {
      const found = root.querySelector(sel);
      if (found) return found;
    } catch (_) {}
    const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
    for (let i = 0; i < all.length; i++) {
      const el = all[i];
      if (el.shadowRoot) {
        const sub = deepQuery(el.shadowRoot, sel);
        if (sub) return sub;
      }
      if (el.tagName === 'IFRAME') {
        try {
          if (el.contentDocument) {
            const sub = deepQuery(el.contentDocument, sel);
            if (sub) return sub;
          }
        } catch (_) {}
      }
    }
    return null;
  }

  function resolve(target, fillVal, selectVal) {
    let el = null;
    if (target.startsWith('@')) {
      const key = target.slice(1);
      el = (window.__tabfs_refs && window.__tabfs_refs[key]) || null;
    } else {
      el = deepQuery(document, target);
    }

    if (!el || !el.isConnected) {
      return JSON.stringify({ ok: false, error: 'element not found: ' + target });
    }

    let r = el.getBoundingClientRect();
    // Only call scrollIntoView if actually outside viewport (avoids forced reflow when already visible)
    if (r.top < 0 || r.bottom > window.innerHeight || r.left < 0 || r.right > window.innerWidth) {
      try { el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
      r = el.getBoundingClientRect();
    }

    let offX = 0, offY = 0;
    let win = el.ownerDocument && el.ownerDocument.defaultView;
    while (win && win !== window) {
      const fe = win.frameElement;
      if (!fe) break;
      const fr = fe.getBoundingClientRect();
      offX += fr.left;
      offY += fr.top;
      win = win.parent;
    }

    const cx = offX + r.left + r.width / 2;
    const cy = offY + r.top + r.height / 2;

    if (fillVal !== null) {
      el.focus();
      const proto = el.tagName === 'TEXTAREA'
        ? HTMLTextAreaElement.prototype
        : (el.tagName === 'INPUT' ? HTMLInputElement.prototype : null);
      const setter = proto && Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      if (setter) {
        setter.call(el, fillVal);
      } else if (el.isContentEditable) {
        el.textContent = fillVal;
      } else {
        el.value = fillVal;
      }
      el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
      el.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
    }

    if (selectVal !== null && el.tagName === 'SELECT') {
      el.focus();
      let matched = false;
      for (const opt of el.options) {
        if (opt.value === selectVal || opt.text.trim() === selectVal) {
          el.value = opt.value;
          matched = true;
          break;
        }
      }
      if (!matched) el.value = selectVal;
      el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
      el.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
    }

    return JSON.stringify({
      ok: true,
      x: cx,
      y: cy,
      w: r.width,
      h: r.height,
      tag: el.tagName.toLowerCase()
    });
  }

  window.__tabfs = { v: 4, a11y, dom, resolve };
  return 'ok';
})()"#;

/// Fast invocation expressions when `window.__tabfs` v4 is already installed.
pub const A11Y_CALL_JS: &str = "window.__tabfs&&window.__tabfs.v===4?window.__tabfs.a11y():'__NEEDS_INIT__'";
pub const DOM_CALL_JS: &str = "window.__tabfs&&window.__tabfs.v===4?window.__tabfs.dom():'__NEEDS_INIT__'";
pub const NEEDS_INIT_SENTINEL: &str = "__NEEDS_INIT__";

/// Fallback full-payload expressions (installs runtime + invokes in 1 round-trip).
pub fn a11y_bootstrap_js() -> String {
    format!("{TABFS_RUNTIME_JS};window.__tabfs.a11y()")
}

pub fn dom_bootstrap_js() -> String {
    format!("{TABFS_RUNTIME_JS};window.__tabfs.dom()")
}

pub fn resolve_call_js(target: &str, fill_value: Option<&str>, select_value: Option<&str>) -> String {
    let t = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".to_string());
    let f = match fill_value {
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    let s = match select_value {
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    format!("window.__tabfs&&window.__tabfs.v===4?window.__tabfs.resolve({t},{f},{s}):'__NEEDS_INIT__'")
}

pub fn resolve_target_js(target: &str, fill_value: Option<&str>, select_value: Option<&str>) -> String {
    let t = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".to_string());
    let f = match fill_value {
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    let s = match select_value {
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    format!("{TABFS_RUNTIME_JS};window.__tabfs.resolve({t},{f},{s})")
}

pub const STORAGE_EXTRACT_JS: &str = r#"(() => {
  function dump(s) {
    const out = {};
    try {
      for (let i = 0; i < s.length; i++) {
        const k = s.key(i);
        out[k] = s.getItem(k);
      }
    } catch (e) {
      out.__error = String(e);
    }
    return out;
  }
  return JSON.stringify({
    origin: location.origin,
    localStorage: dump(window.localStorage),
    sessionStorage: dump(window.sessionStorage)
  }, null, 2);
})()"#;

/// Builds the opt-in GPU-composited `<canvas>` overlay installed during `record start ... cursor`
/// (and/or `record ff Nx`). Renders a translucent glass pointer orb, motion echo trails,
/// damped-spring click press, expanding blue click ripple, and top-right monochrome fast-forward
/// pill badge (`8×`) at native Retina DPR with zero redraws when idle (so `skip-idle` stays exact).
pub fn cursor_overlay_init_js(
    show_cursor: bool,
    init_x: f64,
    init_y: f64,
    ff_label: Option<&str>,
) -> String {
    let ff_json = serde_json::to_string(&ff_label).unwrap_or_else(|_| "null".to_string());
    format!(
        r#"(() => {{
  const SHOW_CUR = {show_cursor};
  const INIT_X = {init_x};
  const INIT_Y = {init_y};
  const INIT_FF = {ff_json};
  if (window.__tabfsOverlay && window.__tabfsOverlay.alive) {{
    window.__tabfsOverlay.setCursorVisible(SHOW_CUR);
    window.__tabfsOverlay.moveTo(INIT_X, INIT_Y);
    window.__tabfsOverlay.setSpeed(INIT_FF ? 8 : 1, INIT_FF);
    return 'reused';
  }}

  const mount = () => {{
    if (!document.documentElement) return;
    let canvas = document.getElementById('__tabfs_cursor_canvas');
    if (!canvas) {{
      canvas = document.createElement('canvas');
      canvas.id = '__tabfs_cursor_canvas';
      canvas.setAttribute('aria-hidden', 'true');
      canvas.setAttribute('data-tabfs-overlay', '1');
      canvas.style.cssText = 'position:fixed;inset:0;width:100vw;height:100vh;pointer-events:none;z-index:2147483647;background:transparent;';
      document.documentElement.appendChild(canvas);
    }}
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    let dpr = window.devicePixelRatio || 1;
    let vw = window.innerWidth || 1440;
    let vh = window.innerHeight || 900;
    const resize = () => {{
      dpr = window.devicePixelRatio || 1;
      vw = window.innerWidth || 1440;
      vh = window.innerHeight || 900;
      canvas.width = Math.max(1, Math.round(vw * dpr));
      canvas.height = Math.max(1, Math.round(vh * dpr));
      dirty = true;
      schedule();
    }};

    let showCursor = SHOW_CUR;
    let cur = {{ x: INIT_X, y: INIT_Y }};
    let prev = {{ x: INIT_X, y: INIT_Y }};
    let prev2 = {{ x: INIT_X, y: INIT_Y }};
    let clicks = [];
    let ffBadge = INIT_FF;
    let ffAlpha = INIT_FF ? 1.0 : 0.0;
    let dirty = true;
    let rafId = 0;
    let alive = true;

    const minJerk = (t) => t * t * t * (10 - 15 * t + 6 * t * t);

    function cursorScaleAt(now) {{
      let scale = 1.0;
      for (let i = 0; i < clicks.length; i++) {{
        const dt = now - clicks[i].at;
        if (dt < -40 || dt > 420) continue;
        if (dt < 0) {{
          const p = (dt + 40) / 40;
          scale *= 1 + 0.04 * minJerk(p);
        }} else if (dt < 70) {{
          const p = dt / 70;
          scale *= 1.04 - 0.24 * (1 - (1 - p) * (1 - p));
        }} else {{
          const s = (dt - 70) / 1000;
          const damp = Math.exp(-16 * s) * Math.cos(24 * s);
          scale *= 1.0 - 0.2 * damp;
        }}
      }}
      return scale;
    }}

    function drawFfBadge(label, alpha) {{
      if (!label || alpha <= 0.01) return;
      const fontSize = 14;
      const padX = 12;
      const h = 28;
      const r = h / 2;
      ctx.save();
      ctx.globalAlpha = alpha;
      ctx.font = '600 ' + fontSize + 'px -apple-system, BlinkMacSystemFont, Inter, sans-serif';
      const textW = ctx.measureText(label).width;
      const iconW = 12;
      const gap = 6;
      const w = Math.round(padX * 2 + iconW + gap + textW);
      const x = vw - 24 - w;
      const y = 20;

      ctx.shadowColor = 'rgba(15, 23, 42, 0.22)';
      ctx.shadowBlur = 12;
      ctx.shadowOffsetY = 4;
      ctx.fillStyle = 'rgba(20, 22, 26, 0.84)';
      ctx.beginPath();
      ctx.roundRect(x, y, w, h, r);
      ctx.fill();
      ctx.restore();

      ctx.save();
      ctx.globalAlpha = alpha;
      ctx.strokeStyle = 'rgba(255, 255, 255, 0.16)';
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.roundRect(x, y, w, h, r);
      ctx.stroke();

      const ix = x + padX;
      const iy = y + h / 2;
      const tri = 4.2;
      ctx.fillStyle = 'rgba(255, 255, 255, 0.92)';
      for (const dx of [0, tri * 1.15]) {{
        ctx.beginPath();
        ctx.moveTo(ix + dx, iy - tri * 0.8);
        ctx.lineTo(ix + dx + tri, iy);
        ctx.lineTo(ix + dx, iy + tri * 0.8);
        ctx.closePath();
        ctx.fill();
      }}

      ctx.font = '600 ' + fontSize + 'px -apple-system, BlinkMacSystemFont, Inter, sans-serif';
      ctx.textBaseline = 'middle';
      ctx.fillStyle = 'rgba(255, 255, 255, 0.96)';
      ctx.fillText(label, ix + iconW + gap, iy + 0.5);
      ctx.restore();
    }}

    function render(now) {{
      rafId = 0;
      if (!alive) return;

      if (!canvas.isConnected && document.documentElement) {{
        document.documentElement.appendChild(canvas);
      }}

      const targetAlpha = ffBadge ? 1.0 : 0.0;
      let animating = false;
      if (Math.abs(ffAlpha - targetAlpha) > 0.01) {{
        ffAlpha += (targetAlpha - ffAlpha) * 0.25;
        if (Math.abs(ffAlpha - targetAlpha) <= 0.01) ffAlpha = targetAlpha;
        animating = true;
      }}

      clicks = clicks.filter((c) => now - c.at <= 480);
      if (clicks.length > 0) animating = true;

      const speed = Math.hypot(cur.x - prev.x, cur.y - prev.y);
      if (speed > 0.25) {{
        animating = true;
      }}

      if (!dirty && !animating) return;
      dirty = false;

      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, vw, vh);

      if (showCursor) {{
        for (const c of clicks) {{
          const dt = now - c.at;
          if (dt >= 0 && dt <= 460) {{
            const p = dt / 460;
            const ease = 1 - Math.pow(1 - p, 3.2);
            const rad = 13 + 30 * ease;
            const alpha = 0.78 * Math.pow(1 - p, 1.6);
            const lw = Math.max(0.7, 2.6 - 1.9 * ease);
            ctx.save();
            ctx.beginPath();
            ctx.arc(c.x, c.y, rad, 0, Math.PI * 2);
            ctx.strokeStyle = c.button === 'right'
              ? 'rgba(99, 102, 241, ' + alpha.toFixed(3) + ')'
              : 'rgba(0, 122, 255, ' + alpha.toFixed(3) + ')';
            ctx.lineWidth = lw;
            ctx.stroke();
            ctx.restore();
          }}
        }}

        const orbR = 14.5 * cursorScaleAt(now);
        if (speed > 9) {{
          for (const [ex, ey, op] of [[prev2.x, prev2.y, 0.045], [prev.x, prev.y, 0.085]]) {{
            ctx.beginPath();
            ctx.arc(ex, ey, orbR * 0.96, 0, Math.PI * 2);
            ctx.fillStyle = 'rgba(92, 98, 110, ' + op + ')';
            ctx.fill();
          }}
        }}

        ctx.save();
        ctx.shadowColor = 'rgba(15, 23, 42, 0.16)';
        ctx.shadowBlur = 10;
        ctx.shadowOffsetY = 2.5;
        ctx.beginPath();
        ctx.arc(cur.x, cur.y, orbR, 0, Math.PI * 2);
        ctx.fillStyle = 'rgba(118, 124, 136, 0.30)';
        ctx.fill();
        ctx.restore();

        ctx.beginPath();
        ctx.arc(cur.x, cur.y, orbR, 0, Math.PI * 2);
        ctx.strokeStyle = 'rgba(255, 255, 255, 0.75)';
        ctx.lineWidth = 1.6;
        ctx.stroke();

        ctx.beginPath();
        ctx.arc(cur.x, cur.y, orbR + 0.8, 0, Math.PI * 2);
        ctx.strokeStyle = 'rgba(15, 23, 42, 0.16)';
        ctx.lineWidth = 0.9;
        ctx.stroke();
      }}

      drawFfBadge(ffBadge, ffAlpha);

      prev2 = prev;
      prev = {{ x: cur.x, y: cur.y }};
      if (animating) schedule();
    }}

    function schedule() {{
      if (!alive || rafId) return;
      rafId = requestAnimationFrame(render);
    }}

    window.addEventListener('resize', resize);
    resize();

    window.__tabfsOverlay = {{
      alive: true,
      moveTo(x, y) {{
        cur = {{ x, y }};
        dirty = true;
        schedule();
      }},
      clickAt(x, y, button) {{
        cur = {{ x, y }};
        clicks.push({{ x, y, button: button || 'left', at: performance.now() }});
        dirty = true;
        schedule();
      }},
      setCursorVisible(v) {{
        showCursor = !!v;
        dirty = true;
        schedule();
      }},
      setSpeed(mult, label) {{
        ffBadge = mult > 1 ? (label || (mult + '×')) : null;
        dirty = true;
        schedule();
      }},
      destroy() {{
        alive = false;
        window.__tabfsOverlay.alive = false;
        if (rafId) cancelAnimationFrame(rafId);
        window.removeEventListener('resize', resize);
        if (canvas && canvas.parentNode) canvas.parentNode.removeChild(canvas);
        delete window.__tabfsOverlay;
      }}
    }};
  }};

  if (document.documentElement) {{
    mount();
  }} else {{
    document.addEventListener('DOMContentLoaded', mount, {{ once: true }});
  }}
  return 'installed';
}})()"#
    )
}
