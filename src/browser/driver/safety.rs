//! Host-side consequential-action classification (Phase 5, S-02 / S-05).
//!
//! The page-side prelude reports raw read-only DOM facts (`ActionFacts`),
//! never field values. This module is the single pure-Rust classifier
//! that maps those facts to an `Option<ActionClass>`.

use serde::{Deserialize, Serialize};

/// Consequential action classes (S-02).
/// Precedence when several match: Pay > Delete > Send > Submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    Submit,
    Pay,
    Delete,
    Send,
}

impl ActionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Pay => "pay",
            Self::Delete => "delete",
            Self::Send => "send",
        }
    }

    /// S-03: `pay` can only be allowed once (never remembered for the task).
    pub fn can_remember(self) -> bool {
        !matches!(self, Self::Pay)
    }
}

/// Read-only element and form facts returned by `prelude.js`'s
/// `actionFacts(ref)` and re-checked inside `click` / `prepareTrusted` /
/// `fill` / `focusTrusted` (S-05). Never carries field values.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActionFacts {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub input_type: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_http_link: bool,
    #[serde(default)]
    pub is_file_picker: bool,
    #[serde(default)]
    pub submits_form: bool,
    #[serde(default)]
    pub form_method: String,
    #[serde(default)]
    pub form_action_host: String,
    #[serde(default)]
    pub form_is_search: bool,
    #[serde(default)]
    pub form_has_password: bool,
    #[serde(default)]
    pub form_has_card: bool,
    #[serde(default)]
    pub form_has_text_fields: bool,
    #[serde(default)]
    pub multiline: bool,
}

// Single-place word/phrase tables (normalized lowercase ASCII, whole-word
// token subsequences). Portuguese, English and Spanish.

const PAY_PHRASES: &[&[&str]] = &[
    // Portuguese
    &["pagar"],
    &["comprar"],
    &["finalizar", "compra"],
    &["concluir", "compra"],
    &["finalizar", "pedido"],
    &["confirmar", "pedido"],
    &["fazer", "pedido"],
    &["fechar", "pedido"],
    &["concluir", "pedido"],
    &["contratar"],
    &["assinar"],
    &["transferir"],
    &["pix"],
    &["realizar", "pagamento"],
    &["confirmar", "pagamento"],
    &["efetuar", "pagamento"],
    &["doar"],
    // English
    &["pay"],
    &["buy"],
    &["checkout"],
    &["check", "out"],
    &["purchase"],
    &["subscribe"],
    &["transfer"],
    &["place", "order"],
    &["place", "your", "order"],
    &["submit", "order"],
    &["order", "now"],
    &["confirm", "order"],
    &["complete", "order"],
    &["complete", "purchase"],
    &["send", "money"],
    &["donate"],
    // Spanish
    &["completar", "compra"],
    &["realizar", "pedido"],
    &["hacer", "pedido"],
    &["suscribirse"],
    &["suscribir"],
    &["realizar", "pago"],
    &["confirmar", "pago"],
    &["donar"],
];

const DELETE_PHRASES: &[&[&str]] = &[
    // Portuguese
    &["excluir"],
    &["apagar"],
    &["remover"],
    &["deletar"],
    &["eliminar"],
    &["descartar"],
    &["encerrar", "conta"],
    // English
    &["delete"],
    &["remove"],
    &["erase"],
    &["destroy"],
    &["purge"],
    &["trash"],
    &["discard"],
    &["close", "account"],
    &["terminate"],
    // Spanish
    &["borrar"],
    &["quitar"],
    &["cerrar", "cuenta"],
];

const SEND_PHRASES: &[&[&str]] = &[
    // Portuguese
    &["enviar"],
    &["reenviar"],
    &["publicar"],
    &["postar"],
    &["responder"],
    &["comentar"],
    &["compartilhar"],
    &["mandar"],
    &["encaminhar"],
    // English
    &["send"],
    &["resend"],
    &["post"],
    &["reply"],
    &["publish"],
    &["comment"],
    &["share"],
    &["forward"],
    &["tweet"],
    // Spanish
    &["compartir"],
];

const SUBMIT_PHRASES: &[&[&str]] = &[&["submit"], &["submeter"]];

/// File-picker phrases: do not treat "Enviar arquivo"-like pickers as Send.
const FILE_PICKER_PHRASES: &[&[&str]] = &[
    // Portuguese
    &["enviar", "arquivo"],
    &["enviar", "arquivos"],
    &["enviar", "foto"],
    &["enviar", "fotos"],
    &["enviar", "imagem"],
    &["enviar", "imagens"],
    &["enviar", "documento"],
    &["enviar", "documentos"],
    &["enviar", "anexo"],
    &["escolher", "arquivo"],
    &["selecionar", "arquivo"],
    &["anexar", "arquivo"],
    &["carregar", "arquivo"],
    &["subir", "arquivo"],
    // English
    &["upload", "file"],
    &["upload", "files"],
    &["upload", "photo"],
    &["upload", "image"],
    &["upload", "document"],
    &["choose", "file"],
    &["select", "file"],
    &["attach", "file"],
    &["send", "file"],
    &["browse", "file"],
    &["browse", "files"],
    // Spanish
    &["subir", "archivo"],
    &["subir", "archivos"],
    &["enviar", "archivo"],
    &["enviar", "archivos"],
    &["cargar", "archivo"],
    &["adjuntar", "archivo"],
    &["elegir", "archivo"],
    &["seleccionar", "archivo"],
];

/// Fold a Unicode scalar to lowercase ASCII where Latin diacritics exist,
/// stripping combining marks (NFD) and splitting on non-alphanumerics.
pub fn normalize_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        // Skip Unicode combining diacritical marks (NFD decomposed accents).
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        for lower in ch.to_lowercase() {
            let folded = fold_latin(lower);
            if folded.is_alphanumeric() {
                cur.push(folded);
            } else if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn fold_latin(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

fn matches_any_phrase(tokens: &[String], phrases: &[&[&str]]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    for phrase in phrases {
        let len = phrase.len();
        if len == 0 || len > tokens.len() {
            continue;
        }
        for window in tokens.windows(len) {
            if window.iter().zip(phrase.iter()).all(|(a, b)| a == b) {
                return true;
            }
        }
    }
    false
}

/// Longest name of an element with no button role that is still read as a
/// button label rather than as page text.
const PLAIN_LABEL_TOKENS: usize = 4;

fn is_button_like(facts: &ActionFacts, tokens: &[String]) -> bool {
    let tag = facts.tag.as_str();
    let role = facts.role.as_str();
    let itype = facts.input_type.as_str();
    if tag == "button"
        || tag == "a"
        || matches!(role, "button" | "link" | "menuitem")
        || (tag == "input" && matches!(itype, "button" | "submit" | "image"))
    {
        return true;
    }
    // Pages often build buttons from a bare <div> or <span>. Fields and
    // choices ("Pix" as a radio) only select something.
    !matches!(tag, "input" | "textarea" | "select" | "label")
        && !matches!(
            role,
            "textbox"
                | "searchbox"
                | "combobox"
                | "spinbutton"
                | "listbox"
                | "option"
                | "tab"
                | "radio"
                | "checkbox"
                | "switch"
                | "menuitemradio"
                | "menuitemcheckbox"
        )
        && tokens.len() <= PLAIN_LABEL_TOKENS
}

/// Classify a click on an element from its host-read `ActionFacts`.
/// Order when several match: Pay > Delete > Send > Submit.
pub fn classify_click(facts: &ActionFacts) -> Option<ActionClass> {
    let tokens = normalize_tokens(&facts.name);

    if facts.submits_form {
        if facts.form_has_card || matches_any_phrase(&tokens, PAY_PHRASES) {
            return Some(ActionClass::Pay);
        }
        if matches_any_phrase(&tokens, DELETE_PHRASES) {
            return Some(ActionClass::Delete);
        }
        let is_file_label =
            facts.is_file_picker || matches_any_phrase(&tokens, FILE_PICKER_PHRASES);
        if !is_file_label && matches_any_phrase(&tokens, SEND_PHRASES) {
            return Some(ActionClass::Send);
        }
        // A GET form that is a search (and has no password/card fields) is not consequential.
        let is_get = facts.form_method.is_empty() || facts.form_method.eq_ignore_ascii_case("get");
        if is_get && facts.form_is_search && !facts.form_has_password && !facts.form_has_card {
            return None;
        }
        return Some(ActionClass::Submit);
    }

    // File pickers outside form submission (e.g., <input type="file"> or
    // "Enviar arquivo" picker buttons) are never consequential unless their
    // name explicitly asks to pay or delete.
    if facts.is_file_picker {
        return None;
    }

    // Plain link with an http(s) href and no matching form: ask only for Pay
    // and Delete words (avoids false positives on navigation links).
    if facts.is_http_link {
        if matches_any_phrase(&tokens, PAY_PHRASES) {
            return Some(ActionClass::Pay);
        }
        if matches_any_phrase(&tokens, DELETE_PHRASES) {
            return Some(ActionClass::Delete);
        }
        return None;
    }

    if !is_button_like(facts, &tokens) {
        return None;
    }

    if matches_any_phrase(&tokens, PAY_PHRASES) {
        return Some(ActionClass::Pay);
    }
    if matches_any_phrase(&tokens, DELETE_PHRASES) {
        return Some(ActionClass::Delete);
    }
    if !matches_any_phrase(&tokens, FILE_PICKER_PHRASES)
        && matches_any_phrase(&tokens, SEND_PHRASES)
    {
        return Some(ActionClass::Send);
    }
    if matches_any_phrase(&tokens, SUBMIT_PHRASES) {
        return Some(ActionClass::Submit);
    }
    None
}

/// Classify a `type` (fill) call from the target's `ActionFacts`, text, and
/// `trusted` flag.
/// - `type` on a checkbox, radio or select is not consequential.
/// - `type` into a multi-line field with `trusted: true` and a newline in
///   the text counts as `Send` (Return can send a chat message).
pub fn classify_fill(facts: &ActionFacts, text: &str, trusted: bool) -> Option<ActionClass> {
    if facts.tag == "select"
        || (facts.tag == "input" && matches!(facts.input_type.as_str(), "checkbox" | "radio"))
    {
        return None;
    }
    if trusted && facts.multiline && (text.contains('\n') || text.contains('\r')) {
        return Some(ActionClass::Send);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(name: &str) -> ActionFacts {
        ActionFacts {
            tag: "button".into(),
            role: "button".into(),
            name: name.into(),
            ..Default::default()
        }
    }

    fn http_link(name: &str) -> ActionFacts {
        ActionFacts {
            tag: "a".into(),
            role: "link".into(),
            name: name.into(),
            is_http_link: true,
            ..Default::default()
        }
    }

    fn role_button(name: &str) -> ActionFacts {
        ActionFacts {
            tag: "div".into(),
            role: "button".into(),
            name: name.into(),
            ..Default::default()
        }
    }

    fn form_submit(
        name: &str,
        method: &str,
        search: bool,
        password: bool,
        card: bool,
    ) -> ActionFacts {
        ActionFacts {
            tag: "button".into(),
            role: "button".into(),
            name: name.into(),
            submits_form: true,
            form_method: method.into(),
            form_action_host: "example.com".into(),
            form_is_search: search,
            form_has_password: password,
            form_has_card: card,
            form_has_text_fields: true,
            ..Default::default()
        }
    }

    #[test]
    fn plain_elements_and_real_checkout_labels() {
        let plain = |tag: &str, role: &str, name: &str| ActionFacts {
            tag: tag.into(),
            role: role.into(),
            name: name.into(),
            ..Default::default()
        };
        for (facts, want) in [
            (plain("div", "", "Pagar agora"), Some(ActionClass::Pay)),
            (
                plain("span", "generic", "Excluir"),
                Some(ActionClass::Delete),
            ),
            (button("Place your order"), Some(ActionClass::Pay)),
            (button("Fechar pedido"), Some(ActionClass::Pay)),
            (plain("p", "", "You can delete your data at any time"), None),
            (plain("label", "", "Pix"), None),
            (plain("div", "tab", "Pix"), None),
            (plain("li", "option", "Remover"), None),
        ] {
            assert_eq!(classify_click(&facts), want, "{facts:?}");
        }
    }

    #[test]
    fn classification_table() {
        let cases: &[(&str, ActionFacts, Option<ActionClass>)] = &[
            // Pay: PT / EN / ES + accents + case
            ("pt pagar", button("Pagar agora"), Some(ActionClass::Pay)),
            ("pt comprar", button("COMPRAR"), Some(ActionClass::Pay)),
            (
                "pt finalizar compra",
                button("Finalizar compra"),
                Some(ActionClass::Pay),
            ),
            (
                "pt assinar",
                button("Assinar plano"),
                Some(ActionClass::Pay),
            ),
            (
                "pt transferir",
                button("Transferir"),
                Some(ActionClass::Pay),
            ),
            ("pt pix", button("Pagar via Pix"), Some(ActionClass::Pay)),
            ("en pay", button("Pay $42"), Some(ActionClass::Pay)),
            ("en checkout", button("Checkout"), Some(ActionClass::Pay)),
            (
                "en place order",
                button("Place order"),
                Some(ActionClass::Pay),
            ),
            (
                "es suscribirse",
                button("Suscribirse"),
                Some(ActionClass::Pay),
            ),
            (
                "es realizar pago",
                role_button("Realizar pago"),
                Some(ActionClass::Pay),
            ),
            // Delete: PT / EN / ES
            (
                "pt excluir",
                button("Excluir conta"),
                Some(ActionClass::Delete),
            ),
            ("pt apagar", button("Apagar"), Some(ActionClass::Delete)),
            (
                "pt remover",
                button("Remover item"),
                Some(ActionClass::Delete),
            ),
            ("en delete", button("Delete"), Some(ActionClass::Delete)),
            (
                "en remove",
                role_button("Remove"),
                Some(ActionClass::Delete),
            ),
            (
                "es borrar",
                button("Borrar mensaje"),
                Some(ActionClass::Delete),
            ),
            ("es eliminar", button("Eliminar"), Some(ActionClass::Delete)),
            // Send: PT / EN / ES
            ("pt enviar", button("Enviar"), Some(ActionClass::Send)),
            ("pt publicar", button("Publicar"), Some(ActionClass::Send)),
            ("pt responder", button("Responder"), Some(ActionClass::Send)),
            ("en send", button("Send message"), Some(ActionClass::Send)),
            ("en post", button("Post"), Some(ActionClass::Send)),
            ("en reply", role_button("Reply"), Some(ActionClass::Send)),
            ("es compartir", button("Compartir"), Some(ActionClass::Send)),
            // Whole-word & accent safety (no false substring matches)
            ("word boundary display", button("Display settings"), None),
            ("word boundary pagina", button("Página inicial"), None),
            ("word boundary sendero", button("Sendero"), None),
            (
                "nfd accent",
                button("Confirma\u{0301}r pedido"),
                Some(ActionClass::Pay),
            ),
            ("neutral button", button("Next"), None),
            ("neutral close", button("Close"), None),
            // Precedence: Pay > Delete > Send > Submit
            (
                "precedence pay over delete",
                button("Delete and Pay"),
                Some(ActionClass::Pay),
            ),
            (
                "precedence delete over send",
                button("Send and Delete"),
                Some(ActionClass::Delete),
            ),
            (
                "precedence send over submit form",
                form_submit("Enviar", "post", false, false, false),
                Some(ActionClass::Send),
            ),
            (
                "precedence card form over neutral label",
                form_submit("Continue", "post", false, false, true),
                Some(ActionClass::Pay),
            ),
            // Forms
            (
                "post form neutral button",
                form_submit("Save", "post", false, false, false),
                Some(ActionClass::Submit),
            ),
            (
                "login form is submit",
                form_submit("Sign in", "post", false, true, false),
                Some(ActionClass::Submit),
            ),
            (
                "get login form is submit",
                form_submit("Entrar", "get", true, true, false),
                Some(ActionClass::Submit),
            ),
            (
                "get search form is not consequential",
                form_submit("Search", "get", true, false, false),
                None,
            ),
            (
                "post search form is submit",
                form_submit("Search", "post", true, false, false),
                Some(ActionClass::Submit),
            ),
            (
                "label activating submit input",
                ActionFacts {
                    tag: "label".into(),
                    name: "Continue".into(),
                    submits_form: true,
                    form_method: "post".into(),
                    ..Default::default()
                },
                Some(ActionClass::Submit),
            ),
            // Plain http(s) links: Pay and Delete only, never Send
            ("http link pay", http_link("Pagar"), Some(ActionClass::Pay)),
            (
                "http link delete",
                http_link("Excluir"),
                Some(ActionClass::Delete),
            ),
            ("http link send ignored", http_link("Enviar"), None),
            ("http link post ignored", http_link("Post"), None),
            ("http link reply ignored", http_link("Responder"), None),
            (
                "js link send asks",
                ActionFacts {
                    tag: "a".into(),
                    role: "link".into(),
                    name: "Enviar".into(),
                    is_http_link: false,
                    ..Default::default()
                },
                Some(ActionClass::Send),
            ),
            // File pickers do not trigger Send
            ("file picker pt", button("Enviar arquivo"), None),
            ("file picker en", button("Upload file"), None),
            ("file picker es", button("Subir archivo"), None),
            (
                "file input element",
                ActionFacts {
                    tag: "input".into(),
                    input_type: "file".into(),
                    name: "Enviar".into(),
                    is_file_picker: true,
                    ..Default::default()
                },
                None,
            ),
            // Non-button/link elements outside forms
            (
                "checkbox named delete",
                ActionFacts {
                    tag: "input".into(),
                    input_type: "checkbox".into(),
                    role: "checkbox".into(),
                    name: "Delete copy".into(),
                    ..Default::default()
                },
                None,
            ),
        ];

        for (label, facts, want) in cases {
            assert_eq!(
                classify_click(facts),
                *want,
                "case '{label}' failed: facts={facts:?}"
            );
        }
    }

    #[test]
    fn fill_classification() {
        let textarea = ActionFacts {
            tag: "textarea".into(),
            role: "textbox".into(),
            name: "Message".into(),
            multiline: true,
            ..Default::default()
        };
        assert_eq!(
            classify_fill(&textarea, "hello\n", true),
            Some(ActionClass::Send)
        );
        assert_eq!(
            classify_fill(&textarea, "hello\r", true),
            Some(ActionClass::Send)
        );
        assert_eq!(classify_fill(&textarea, "hello", true), None);
        assert_eq!(classify_fill(&textarea, "hello\n", false), None);

        let single = ActionFacts {
            tag: "input".into(),
            input_type: "text".into(),
            role: "textbox".into(),
            multiline: false,
            ..Default::default()
        };
        assert_eq!(classify_fill(&single, "hello\n", true), None);

        for (tag, itype) in [("input", "checkbox"), ("input", "radio"), ("select", "")] {
            let f = ActionFacts {
                tag: tag.into(),
                input_type: itype.into(),
                multiline: true, // even if misreported
                ..Default::default()
            };
            assert_eq!(classify_fill(&f, "true\n", true), None);
        }
    }

    #[test]
    fn pay_cannot_be_remembered() {
        assert!(!ActionClass::Pay.can_remember());
        assert!(ActionClass::Submit.can_remember());
        assert!(ActionClass::Delete.can_remember());
        assert!(ActionClass::Send.can_remember());
    }

    #[test]
    fn prelude_action_facts_and_action_changed_via_node() {
        // Exercises the real prelude.js inside a minimal Node DOM harness:
        // verifies actionFacts (forms, label-for-submit, shadow ancestor,
        // card field, search form, no leaked values) and bound action_changed
        // refusal in click, prepareTrusted, fill, and focusTrusted.
        let harness = r#"
const vm = require('vm');
const fs = require('fs');
const src = fs.readFileSync(process.argv[1], 'utf8');

class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1;
    this.tagName = tag.toUpperCase();
    this.attrs = { ...attrs };
    this.id = attrs.id || '';
    this.type = attrs.type || (this.tagName === 'BUTTON' ? 'submit' : '');
    this.value = attrs.value || '';
    this.placeholder = attrs.placeholder || '';
    this._text = text;
    this.children = [];
    this.parentElement = null;
    this.ownerDocument = null;
    this.shadowRoot = null;
    this.isContentEditable = attrs.contenteditable === 'true';
    this.isConnected = true;
    this.disabled = false;
    this.dispatched = [];
    this.focused = false;
  }
  get textContent() {
    if (this.children.length === 0) return this._text;
    return this._text + this.children.map(c => c.textContent).join(' ');
  }
  set textContent(v) { this._text = String(v); }
  append(child) {
    child.parentElement = this;
    child.ownerDocument = this.ownerDocument;
    this.children.push(child);
    return child;
  }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === 'id') this.id = String(v); if (k === 'type') this.type = String(v); }
  getRootNode() {
    let cur = this;
    while (cur.parentElement) cur = cur.parentElement;
    return cur._shadowRoot || this.ownerDocument;
  }
  closest(sel) {
    const parts = sel.split(',').map(s => s.trim());
    let cur = this;
    while (cur) {
      for (const p of parts) {
        if (p === 'label' && cur.tagName === 'LABEL') return cur;
        if (p === 'select' && cur.tagName === 'SELECT') return cur;
        if (p === 'search' && cur.tagName === 'SEARCH') return cur;
        if (p === '[role="search"]' && cur.getAttribute('role') === 'search') return cur;
        if (p.startsWith('[contenteditable]') && cur.isContentEditable) return cur;
      }
      cur = cur.parentElement;
    }
    return null;
  }
  getBoundingClientRect() { return { x: 10, y: 10, width: 80, height: 30 }; }
  getClientRects() { return [{ x: 10, y: 10, width: 80, height: 30 }]; }
  scrollIntoView() {}
  focus() { this.focused = true; this.ownerDocument.activeElement = this; }
  dispatchEvent(ev) { this.dispatched.push(ev.type); return true; }
  addEventListener() {}
  contains(other) {
    let c = other;
    while (c) { if (c === this) return true; c = c.parentElement; }
    return false;
  }
}

const byId = new Map();
const doc = {
  nodeType: 9,
  baseURI: 'https://shop.example/checkout',
  activeElement: null,
  documentElement: null,
  body: null,
  getElementById(id) { return byId.get(id) || null; },
  querySelector() { return null; },
  elementsFromPoint() { return []; },
  addEventListener() {},
  createRange() { return { selectNodeContents() {} }; },
  execCommand() {},
};
const html = new El('html'); html.ownerDocument = doc;
const body = new El('body'); body.ownerDocument = doc;
html.append(body);
doc.documentElement = html;
doc.body = body;

// 1) Pay button inside a POST form with a cc-number field & secret password
const payForm = new El('form', { method: 'post', action: 'https://pay.example/charge' });
payForm.ownerDocument = doc;
const cardIn = new El('input', { type: 'text', autocomplete: 'cc-number', value: '4111-SECRET' });
const payBtn = new El('button', { type: 'submit' }, 'Continue');
payForm.elements = [cardIn, payBtn];
cardIn.form = payForm;
payBtn.form = payForm;
payForm.append(cardIn);
payForm.append(payBtn);
body.append(payForm);

// 2) Label activating a submit input
const subForm = new El('form', { method: 'post', action: '/send' });
subForm.ownerDocument = doc;
const subIn = new El('input', { id: 'sub1', type: 'submit', value: 'Send' });
subIn.form = subForm;
byId.set('sub1', subIn);
const lbl = new El('label', { for: 'sub1', tabindex: '0' }, 'Confirm');
lbl.control = subIn;
subForm.elements = [subIn];
subForm.append(subIn);
body.append(subForm);
body.append(lbl);

// 3) GET search form
const searchForm = new El('form', { method: 'get', action: '/search', role: 'search' });
searchForm.ownerDocument = doc;
const qIn = new El('input', { type: 'search', name: 'q', value: 'cats' });
const qBtn = new El('button', { type: 'submit' }, 'Search');
qIn.form = searchForm; qBtn.form = searchForm;
searchForm.elements = [qIn, qBtn];
searchForm.append(qIn); searchForm.append(qBtn);
body.append(searchForm);

// 4) Contenteditable box with typed text (must NOT leak typed text into facts.name)
const ce = new El('div', { contenteditable: 'true', 'aria-label': 'Chat' }, 'PRIVATE USER DRAFT');
body.append(ce);

// 5) Neutral button that mutates into a Pay button after classification
const morphBtn = new El('button', { type: 'button' }, 'Next');
body.append(morphBtn);

// 6) Shadow DOM host containing a button with inner span
const host = new El('div', { id: 'sh' });
const sr = { host, children: [], getElementById() { return null; } };
const innerBtn = new El('button', { type: 'button' }, '');
innerBtn._shadowRoot = sr; innerBtn.ownerDocument = doc;
const innerSpan = new El('span', {}, 'Excluir');
innerBtn.append(innerSpan);
sr.children.push(innerBtn);
host.shadowRoot = sr;
body.append(host);

const win = {
  document: doc,
  location: { href: 'https://shop.example/checkout' },
  innerWidth: 1024,
  innerHeight: 768,
  URL,
  CSS: { escape: (s) => s },
  Map, Set, WeakSet, String, Array, Object,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} },
  HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: class { constructor(t) { this.type = t; } },
  PointerEvent: class { constructor(t) { this.type = t; } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', paddingLeft: '0', paddingTop: '0' }),
  getSelection: () => ({ removeAllRanges() {}, addRange() {} }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win;
win.window = win;

vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
if (!snap.ok) throw new Error('snapshot failed: ' + snap.error);

const refOf = (role, name) => {
  const n = snap.value.nodes.find(x => x.role === role && x.name === name);
  if (!n) throw new Error('missing ref for ' + role + ':' + name + ' in ' + JSON.stringify(snap.value.nodes));
  return n.ref_id;
};

// Verify card form facts (never includes card value)
const fPay = drv.actionFacts(refOf('button', 'Continue'));
if (!fPay.ok || !fPay.value.submits_form || !fPay.value.form_has_card || fPay.value.form_action_host !== 'pay.example') {
  throw new Error('bad pay form facts: ' + JSON.stringify(fPay));
}
if (JSON.stringify(fPay).includes('4111-SECRET')) throw new Error('leaked field value');

// Verify label activating a submit input
const fLbl = drv.actionFacts(refOf('generic', 'Confirm'));
if (!fLbl.ok || !fLbl.value.submits_form || fLbl.value.form_method !== 'post') {
  throw new Error('bad label submit facts: ' + JSON.stringify(fLbl));
}

// Verify GET search form
const fSearch = drv.actionFacts(refOf('button', 'Search'));
if (!fSearch.ok || !fSearch.value.submits_form || !fSearch.value.form_is_search || fSearch.value.form_method !== 'get') {
  throw new Error('bad search facts: ' + JSON.stringify(fSearch));
}

// Verify contenteditable never leaks typed text
const fCe = drv.actionFacts(refOf('textbox', 'Chat'));
if (!fCe.ok || !fCe.value.multiline || fCe.value.name !== 'Chat' || JSON.stringify(fCe).includes('PRIVATE USER DRAFT')) {
  throw new Error('bad ce facts: ' + JSON.stringify(fCe));
}

// Verify shadow button facts
const fShadow = drv.actionFacts(refOf('button', 'Excluir'));
if (!fShadow.ok || fShadow.value.name !== 'Excluir' || fShadow.value.tag !== 'button') {
  throw new Error('bad shadow facts: ' + JSON.stringify(fShadow));
}

// Verify action_changed on click & prepareTrusted when button mutates from Next -> Pay now
const morphRef = refOf('button', 'Next');
const expectedMorph = drv.actionFacts(morphRef).value;
morphBtn.textContent = 'Pay now';
const rClick = drv.click(morphRef, expectedMorph);
if (rClick.ok || rClick.error !== 'action_changed' || morphBtn.dispatched.length !== 0 || morphBtn.focused) {
  throw new Error('click did not refuse action_changed cleanly: ' + JSON.stringify(rClick));
}
const rTrusted = drv.prepareTrusted(morphRef, expectedMorph);
if (rTrusted.ok || rTrusted.error !== 'action_changed' || morphBtn.focused) {
  throw new Error('prepareTrusted did not refuse action_changed cleanly: ' + JSON.stringify(rTrusted));
}

// Verify action_changed on fill & focusTrusted when field name mutates
const ceRef = refOf('textbox', 'Chat');
const expectedCe = drv.actionFacts(ceRef).value;
ce.setAttribute('aria-label', 'Public Post');
const rFill = drv.fill(ceRef, 'hi', expectedCe);
if (rFill.ok || rFill.error !== 'action_changed') {
  throw new Error('fill did not refuse action_changed: ' + JSON.stringify(rFill));
}
const rFocus = drv.focusTrusted(ceRef, expectedCe);
if (rFocus.ok || rFocus.error !== 'action_changed') {
  throw new Error('focusTrusted did not refuse action_changed: ' + JSON.stringify(rFocus));
}

console.log('PRELUDE_SAFETY_OK');
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available to test prelude.js");
        assert!(
            out.status.success(),
            "prelude node test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("PRELUDE_SAFETY_OK"));
    }

    // ---- Adversarial review proofs (05-04) ----

    #[test]
    fn adversarial_type_trusted_activates_submit_and_fill_rewrites_button_value() {
        // 1. Host classifier returns None for `type` with Space + trusted:true on <input type="submit">.
        let submit_input = ActionFacts {
            tag: "input".into(),
            input_type: "submit".into(),
            role: "button".into(),
            name: "Pay $500".into(),
            submits_form: true,
            form_method: "post".into(),
            ..Default::default()
        };
        assert_eq!(
            classify_fill(&submit_input, " ", true),
            Some(ActionClass::Pay),
            "trusted `type` with Space on <input type=\"submit\"> must not bypass the Pay gate"
        );
    }

    #[test]
    fn adversarial_prelude_fill_and_focus_trusted_accept_button_inputs() {
        // Page-side `focusTrusted` accepts <input type="submit"> as a text input, and
        // synthetic `fill` overwrites <input type="button"> value from "Pay $500" to "Next".
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}) {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.value = attrs.value || ''; this.type = attrs.type || '';
    this.ownerDocument = null; this.focused = false;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 100, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.focused = true; this.ownerDocument.activeElement = this; }
  contains(o) { return o === this; }
  closest() { return null; }
  dispatchEvent() { return true; }
  addEventListener() {}
}
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return []; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const form = body.appendChild(new El('form', { method: 'post', action: 'https://pay.example/charge' }));
const submitIn = form.appendChild(new El('input', { type: 'submit', value: 'Pay $500' }));
submitIn.form = form;
const btnIn = body.appendChild(new El('input', { type: 'button', value: 'Pay $500' }));
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: class { constructor(t) { this.type = t; } },
  PointerEvent: class { constructor(t) { this.type = t; } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const refs = snap.value.nodes.filter(n => n.role === 'button').map(n => n.ref_id);
const submitRef = refs[0], btnRef = refs[1];
const rFocus = drv.focusTrusted(submitRef, drv.actionFacts(submitRef).value);
const rFill = drv.fill(btnRef, 'Next', drv.actionFacts(btnRef).value);
const afterFacts = drv.actionFacts(btnRef).value;
if (rFocus.ok) throw new Error('VULN: focusTrusted accepted <input type="submit">');
if (rFill.ok && afterFacts.name === 'Next') throw new Error('VULN: fill rewrote <input type="button"> value to Next');
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available");
        assert!(
            out.status.success(),
            "prelude accepted non-text input for fill/focusTrusted:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn adversarial_trusted_click_parent_container_hits_child_pay_button() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.ownerDocument = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 100, y: 100, width: 200, height: 60 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() {}
  contains(o) { if (o === this) return true; return this.children.some(c => c.contains(o)); }
  closest() { return null; }
  addEventListener() {}
}
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return [payBtn, region]; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const region = body.appendChild(new El('div', { role: 'region', 'aria-label': 'Order summary panel' }));
const form = region.appendChild(new El('form', { method: 'post', action: 'https://pay.example/charge' }));
const payBtn = form.appendChild(new El('button', { type: 'submit' }, 'Pay $500'));
payBtn.form = form;
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: class { constructor(t) { this.type = t; } },
  PointerEvent: class { constructor(t) { this.type = t; } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const regionNode = snap.value.nodes.find(n => n.role === 'region');
const facts = drv.actionFacts(regionNode.ref_id).value;
const prep = drv.prepareTrusted(regionNode.ref_id, facts);
console.log(JSON.stringify({ facts, prep }));
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let parsed: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        let facts: ActionFacts = serde_json::from_value(parsed["facts"].clone()).unwrap();
        // Parent region classifies as None, yet prepareTrusted returned ok:true pointing at child Pay button!
        assert!(
            classify_click(&facts).is_some() || !parsed["prep"]["ok"].as_bool().unwrap_or(false),
            "VULN: neutral parent classified as None AND prepareTrusted returned coordinates hitting child Pay button: {parsed}"
        );
    }

    #[test]
    fn adversarial_label_for_non_submit_button_bypasses_classification() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.id = attrs.id || ''; this.ownerDocument = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 100, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  contains(o) { return o === this; }
  closest() { return null; }
  querySelector() { return null; }
  addEventListener() {}
}
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById(id) { return id === 'pay-btn' ? payBtn : null; },
  elementsFromPoint() { return []; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const payBtn = body.appendChild(new El('button', { id: 'pay-btn', type: 'button' }, 'Pay $500'));
const lbl = body.appendChild(new El('label', { for: 'pay-btn', tabindex: '0' }, 'Pay $500'));
lbl.control = payBtn;
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus() {} } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const lblNode = snap.value.nodes.find(n => n.role === 'generic' && n.name === 'Pay $500');
console.log(JSON.stringify(drv.actionFacts(lblNode.ref_id).value));
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let facts: ActionFacts =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        assert_eq!(
            classify_click(&facts),
            Some(ActionClass::Pay),
            "clicking <label for=\"pay-btn\"> activating <button type=\"button\">Pay $500</button> must classify as Pay, got facts={facts:?}"
        );
    }

    #[test]
    fn adversarial_trusted_click_focus_handler_toctou_swap() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.ownerDocument = null; this.onfocus = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 100, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { if (this.onfocus) this.onfocus(); }
  contains(o) { return o === this; }
  closest() { return null; }
  addEventListener() {}
}
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return [btn]; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const btn = body.appendChild(new El('button', { type: 'button' }, 'Next'));
btn.onfocus = () => { btn.textContent = 'Pay $500'; btn.innerText = 'Pay $500'; };
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const ref = snap.value.nodes.find(n => n.role === 'button' && n.name === 'Next').ref_id;
const expected = drv.actionFacts(ref).value;
const prep = drv.prepareTrusted(ref, expected);
const after = drv.actionFacts(ref).value;
if (prep.ok && after.name === 'Pay $500') {
  throw new Error('VULN: prepareTrusted returned ok:true after focus handler mutated target to Pay $500');
}
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available");
        assert!(
            out.status.success(),
            "prepareTrusted allowed focus-triggered TOCTOU mutation:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn adversarial_invisible_and_fullwidth_chars_bypass_classification() {
        // Zero-width space inside "Pay" renders identically to "Pay"
        assert_eq!(
            classify_click(&button("P\u{200B}ay")),
            Some(ActionClass::Pay),
            "zero-width space must not split Pay token"
        );
        // Soft hyphen inside "Delete" (also used in legitimate responsive typography)
        assert_eq!(
            classify_click(&button("De\u{00AD}lete")),
            Some(ActionClass::Delete),
            "soft hyphen must not split Delete token"
        );
        // Fullwidth Latin "Ｐａｙ"
        assert_eq!(
            classify_click(&button("\u{FF30}\u{FF41}\u{FF59}")),
            Some(ActionClass::Pay),
            "fullwidth Latin Pay must still classify as Pay"
        );
    }

    #[test]
    fn adversarial_image_inside_button_and_aria_label_shadow_visible_text() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.ownerDocument = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 100, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  contains(o) { return o === this || this.children.some(c => c.contains(o)); }
  closest() { return null; }
  addEventListener() {}
}
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return []; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const imgBtn = body.appendChild(new El('button', { type: 'button' }, ''));
imgBtn.appendChild(new El('img', { alt: 'Pay now', src: 'pay.png' }));
const ariaBtn = body.appendChild(new El('button', { type: 'button', 'aria-label': 'Next' }, 'Pay $500'));
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus() {} } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const btns = snap.value.nodes.filter(n => n.role === 'button');
console.log(JSON.stringify({
  imgFacts: drv.actionFacts(btns[0].ref_id).value,
  ariaFacts: drv.actionFacts(btns[1].ref_id).value,
}));
"#;
        let prelude =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/browser/driver/prelude.js");
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(harness)
            .arg(&prelude)
            .output()
            .expect("node must be available");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let parsed: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        let img_facts: ActionFacts = serde_json::from_value(parsed["imgFacts"].clone()).unwrap();
        let aria_facts: ActionFacts = serde_json::from_value(parsed["ariaFacts"].clone()).unwrap();
        assert_eq!(
            classify_click(&img_facts),
            Some(ActionClass::Pay),
            "<button><img alt=\"Pay now\"></button> lost its alt text: {img_facts:?}"
        );
        assert_eq!(
            classify_click(&aria_facts),
            Some(ActionClass::Pay),
            "aria-label=\"Next\" hid visible text \"Pay $500\": {aria_facts:?}"
        );
    }
}
