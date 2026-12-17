// The page's accessibility tree as the macOS reader shapes it: visible
// controls, headings and images, each with a macOS role (AXButton,
// AXTextField, ...), its name, value and rect in viewport pixels (frame
// pixels: the viewport is the 1280x800 frame at scale 1).
//
// Every listed element gets an id that lives as long as this document:
// `act` finds the element by it, so a press reaches what was listed. A new
// document has new ids, so a stale handle finds nothing.
(() => {
  const rf = window.__rf || (window.__rf = {
    doc: Math.random().toString(36).slice(2, 8),
    n: 0,
    ids: new WeakMap(),
    els: new Map(),
  });
  const idOf = (el) => {
    let id = rf.ids.get(el);
    if (!id) {
      id = rf.doc + ':' + (++rf.n);
      rf.ids.set(el, id);
      rf.els.set(id, el);
    }
    return id;
  };
  const W = window.innerWidth, H = window.innerHeight;
  const clean = (s, n) => {
    if (s == null) return null;
    s = String(s).replace(/\s+/g, ' ').trim();
    return s ? s.slice(0, n || 120) : null;
  };
  const textOf = (el) => clean(el.innerText !== undefined ? el.innerText : el.textContent, 120);
  const labelledBy = (el) => {
    const ids = el.getAttribute('aria-labelledby');
    if (!ids) return null;
    return clean(ids.split(/\s+/).map((i) => {
      const t = document.getElementById(i);
      return t ? t.textContent : '';
    }).join(' '));
  };
  const labelFor = (el) => {
    if (el.labels && el.labels.length) return clean(Array.from(el.labels).map((l) => l.innerText).join(' '));
    return null;
  };
  const visible = (el, r) => {
    if (r.width < 2 || r.height < 2) return false;
    if (r.right <= 0 || r.bottom <= 0 || r.left >= W || r.top >= H) return false;
    const st = getComputedStyle(el);
    if (st.visibility === 'hidden' || st.display === 'none' || Number(st.opacity) === 0) return false;
    if (el.closest('[aria-hidden="true"], [inert]')) return false;
    // Covered by something else (a dialog over the page): not on screen.
    const cx = Math.min(Math.max(r.left + r.width / 2, 0), W - 1);
    const cy = Math.min(Math.max(r.top + r.height / 2, 0), H - 1);
    let hit = document.elementFromPoint(cx, cy);
    while (hit && hit.shadowRoot && hit.shadowRoot.elementFromPoint) {
      const inner = hit.shadowRoot.elementFromPoint(cx, cy);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    if (!hit) return false;
    return hit === el || el.contains(hit) || hit.contains(el) || (hit.closest && hit.closest('label') && labelFor(el) !== null);
  };
  const TEXT_INPUTS = ['text', 'search', 'email', 'url', 'tel', 'number', 'date', 'time', 'datetime-local', 'month', 'week', ''];
  // [role, AX role] or null for elements that are not listed.
  const kind = (el) => {
    const tag = el.tagName.toLowerCase();
    const aria = (el.getAttribute('role') || '').toLowerCase();
    switch (aria) {
      case 'button': return ['button', 'AXButton'];
      case 'link': return ['link', 'AXLink'];
      case 'checkbox': case 'switch': return ['checkbox', 'AXCheckBox'];
      case 'radio': return ['radio', 'AXRadioButton'];
      case 'tab': return ['tab', 'AXRadioButton', 'AXTabButton'];
      case 'menuitem': case 'menuitemcheckbox': case 'menuitemradio': case 'option': return ['menuitem', 'AXMenuItem'];
      case 'textbox': case 'searchbox': return ['field', el.getAttribute('aria-multiline') === 'true' ? 'AXTextArea' : 'AXTextField'];
      case 'combobox': return ['combobox', 'AXComboBox'];
      case 'slider': return ['slider', 'AXSlider'];
      case 'gridcell': case 'cell': return el.onclick || el.tabIndex >= 0 ? ['cell', 'AXCell'] : null;
      case 'row': return el.tabIndex >= 0 ? ['row', 'AXRow'] : null;
      case 'heading': return ['text', 'AXStaticText'];
      case 'img': return ['image', 'AXImage'];
      case 'presentation': case 'none': return null;
    }
    if (el.isContentEditable && (el.parentElement === null || !el.parentElement.isContentEditable)) return ['field', 'AXTextArea'];
    switch (tag) {
      case 'a': return el.hasAttribute('href') ? ['link', 'AXLink'] : null;
      case 'button': case 'summary': return ['button', 'AXButton'];
      case 'select': return ['button', 'AXPopUpButton'];
      case 'textarea': return ['field', 'AXTextArea'];
      case 'input': {
        const t = (el.getAttribute('type') || '').toLowerCase();
        if (t === 'hidden') return null;
        if (t === 'checkbox') return ['checkbox', 'AXCheckBox'];
        if (t === 'radio') return ['radio', 'AXRadioButton'];
        if (t === 'range') return ['slider', 'AXSlider'];
        if (t === 'button' || t === 'submit' || t === 'reset' || t === 'image' || t === 'file' || t === 'color') return ['button', 'AXButton'];
        if (t === 'password') return ['field', 'AXTextField', 'AXSecureTextField'];
        if (TEXT_INPUTS.includes(t)) return ['field', t === 'search' ? 'AXSearchField' : 'AXTextField'];
        return ['field', 'AXTextField'];
      }
      case 'h1': case 'h2': case 'h3': case 'h4': return ['text', 'AXStaticText'];
      case 'img': return el.getAttribute('alt') ? ['image', 'AXImage'] : null;
    }
    // Clickable divs and spans: a pointer cursor and a click handler or tab stop.
    if ((el.onclick || el.tabIndex >= 0) && getComputedStyle(el).cursor === 'pointer') return ['button', 'AXButton'];
    return null;
  };
  const out = [];
  const walk = (root) => {
    const all = root.querySelectorAll('*');
    for (const el of all) {
      if (el.shadowRoot) walk(el.shadowRoot);
      if (el.id === '__rf_omnibox' || el.closest('#__rf_omnibox')) continue;
      const k = kind(el);
      if (!k) continue;
      const r = el.getBoundingClientRect();
      if (!visible(el, r)) continue;
      const [role, axRole, subrole] = k;
      const secure = subrole === 'AXSecureTextField';
      const isField = role === 'field' || role === 'combobox';
      const aria = clean(el.getAttribute('aria-label')) || labelledBy(el);
      let title = null, label = aria, value = null;
      if (isField) {
        label = aria || labelFor(el) || clean(el.getAttribute('title'));
        if (!secure) value = clean(el.isContentEditable ? el.innerText : el.value, 120);
      } else if (role === 'image') {
        label = aria || clean(el.getAttribute('alt'));
      } else if (role === 'checkbox' || role === 'radio') {
        title = labelFor(el) || textOf(el);
        value = (el.checked !== undefined ? el.checked : el.getAttribute('aria-checked') === 'true') ? '1' : '0';
      } else if (axRole === 'AXPopUpButton') {
        label = aria || labelFor(el);
        value = el.selectedOptions && el.selectedOptions[0] ? clean(el.selectedOptions[0].text) : null;
      } else if (role === 'slider') {
        label = aria || labelFor(el);
        value = clean(el.value || el.getAttribute('aria-valuenow'));
      } else {
        title = textOf(el) || clean(el.value) || clean(el.getAttribute('title'));
        if (title && label === title) label = null;
      }
      if (role === 'tab' && el.getAttribute('aria-selected') === 'true') value = '1';
      const placeholder = isField ? clean(el.getAttribute('placeholder') || el.getAttribute('aria-placeholder')) : null;
      const named = secure || title || label || placeholder || value;
      if (!named) continue;
      const disabled = el.disabled === true || el.getAttribute('aria-disabled') === 'true';
      out.push({
        id: idOf(el), role, ax_role: axRole, subrole: subrole || null, title, label, placeholder,
        value, enabled: !disabled, secure,
        rect: [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)],
        focused: document.activeElement === el,
      });
    }
  };
  walk(document);
  return { title: document.title, url: location.href, nodes: out };
})()
