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
    Download,
}

impl ActionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Pay => "pay",
            Self::Delete => "delete",
            Self::Send => "send",
            Self::Download => "download",
        }
    }

    /// S-03: `pay` and `download` can only be allowed once (never remembered
    /// for the task).
    pub fn can_remember(self) -> bool {
        !matches!(self, Self::Pay | Self::Download)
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
    pub visible_name: String,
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

impl ActionFacts {
    /// Label shown on the permission card and audit trail: visible text first,
    /// falling back to `name` when visible text is absent.
    pub fn card_label(&self) -> &str {
        if !self.visible_name.is_empty() {
            &self.visible_name
        } else {
            &self.name
        }
    }
}

// Single-place word/phrase tables (normalized lowercase ASCII, whole-word
// token subsequences). Portuguese, English, Spanish, French, German and Italian.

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
    // French
    &["payer"],
    &["acheter"],
    &["commander"],
    &["valider", "la", "commande"],
    &["valider", "commande"],
    &["passer", "commande"],
    &["passer", "la", "commande"],
    &["confirmer", "la", "commande"],
    &["confirmer", "commande"],
    &["confirmer", "le", "paiement"],
    &["confirmer", "paiement"],
    &["finaliser", "la", "commande"],
    &["finaliser", "commande"],
    &["finaliser", "l", "achat"],
    &["finaliser", "achat"],
    &["regler"],
    &["s", "abonner"],
    &["abonner"],
    &["transferer"],
    &["faire", "un", "don"],
    // German
    &["bezahlen"],
    &["jetzt", "zahlen"],
    &["kaufen"],
    &["bestellen"],
    &["zur", "kasse"],
    &["zahlungspflichtig", "bestellen"],
    &["kostenpflichtig", "bestellen"],
    &["bestellung", "abschliessen"],
    &["bestellung", "aufgeben"],
    &["bestellung", "bestatigen"],
    &["zahlung", "bestatigen"],
    &["abonnieren"],
    &["uberweisen"],
    &["spenden"],
    // Italian
    &["pagare"],
    &["paga"],
    &["acquistare"],
    &["acquista"],
    &["comprare"],
    &["compra", "ora"],
    &["compra", "subito"],
    &["ordina", "ora"],
    &["conferma", "ordine"],
    &["conferma", "l", "ordine"],
    &["completa", "ordine"],
    &["completa", "l", "ordine"],
    &["effettua", "ordine"],
    &["effettua", "l", "ordine"],
    &["completa", "acquisto"],
    &["completa", "l", "acquisto"],
    &["conferma", "pagamento"],
    &["conferma", "il", "pagamento"],
    &["procedi", "al", "pagamento"],
    &["abbonati"],
    &["abbonarsi"],
    &["trasferisci"],
    &["donare"],
    &["dona", "ora"],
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
    // French
    &["supprimer"],
    &["effacer"],
    &["retirer"],
    &["detruire"],
    &["fermer", "le", "compte"],
    &["fermer", "compte"],
    &["mettre", "a", "la", "corbeille"],
    // German
    &["loschen"],
    &["entfernen"],
    &["verwerfen"],
    &["konto", "schliessen"],
    &["in", "den", "papierkorb"],
    // Italian
    &["elimina"],
    &["eliminare"],
    &["cancella"],
    &["cancellare"],
    &["rimuovi"],
    &["rimuovere"],
    &["chiudi", "account"],
    &["chiudi", "conto"],
    &["sposta", "nel", "cestino"],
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
    // French
    &["envoyer"],
    &["renvoyer"],
    &["publier"],
    &["repondre"],
    &["commenter"],
    &["partager"],
    // German
    &["senden"],
    &["abschicken"],
    &["absenden"],
    &["veroffentlichen"],
    &["posten"],
    &["antworten"],
    &["kommentieren"],
    &["teilen"],
    &["weiterleiten"],
    // Italian
    &["invia"],
    &["inviare"],
    &["pubblica"],
    &["pubblicare"],
    &["rispondi"],
    &["rispondere"],
    &["commenta"],
    &["condividi"],
    &["condividere"],
    &["inoltra"],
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
    // French
    &["envoyer", "fichier"],
    &["envoyer", "un", "fichier"],
    &["choisir", "fichier"],
    &["choisir", "un", "fichier"],
    &["joindre", "un", "fichier"],
    &["telecharger", "un", "fichier"],
    // German
    &["datei", "senden"],
    &["datei", "hochladen"],
    &["datei", "auswahlen"],
    &["datei", "anhangen"],
    // Italian
    &["invia", "file"],
    &["carica", "file"],
    &["scegli", "file"],
    &["allega", "file"],
];

/// Invisible format characters stripped from both classification tokens and
/// card/audit labels so zero-width or bidi runes cannot split or disguise words.
pub fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
    )
}

/// Fold a Unicode scalar to lowercase ASCII where Latin diacritics or
/// full-width ASCII exist, stripping combining marks and invisible format
/// characters, and splitting on non-alphanumerics.
pub fn normalize_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        // Skip combining diacritical marks (NFD) and invisible format characters.
        if ('\u{0300}'..='\u{036f}').contains(&ch) || is_invisible_format_char(ch) {
            continue;
        }
        // Fold full-width ASCII (U+FF01..=U+FF5E) to standard ASCII.
        let ch = if ('\u{ff01}'..='\u{ff5e}').contains(&ch) {
            char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch)
        } else {
            ch
        };
        if ch == 'ß' || ch == 'ẞ' {
            cur.push_str("ss");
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
    // Count PLAIN_LABEL_TOKENS on visible_name when present so joining
    // aria-label / icon alt text cannot disqualify a short visible label.
    let label_tokens = if facts.visible_name.is_empty() {
        tokens.len()
    } else {
        normalize_tokens(&facts.visible_name).len()
    };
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
        && label_tokens <= PLAIN_LABEL_TOKENS
}

/// Classify a click on an element from its host-read `ActionFacts`.
/// Order when several match: Pay > Delete > Send > Submit.
pub fn classify_click(facts: &ActionFacts) -> Option<ActionClass> {
    // Lume cannot inspect cross-origin iframe contents: always ask as Submit.
    if facts.tag == "iframe" {
        return Some(ActionClass::Submit);
    }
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
/// - `type` on a button-like or submit control classifies like a click on it.
/// - `type` on a checkbox, radio or select is not consequential.
/// - `type` into a multi-line field with `trusted: true` and a newline in
///   the text counts as `Send` (Return can send a chat message).
pub fn classify_fill(facts: &ActionFacts, text: &str, trusted: bool) -> Option<ActionClass> {
    let is_button_control = facts.submits_form
        || facts.tag == "button"
        || facts.role == "button"
        || facts.tag == "iframe"
        || (facts.tag == "input"
            && matches!(
                facts.input_type.as_str(),
                "submit" | "button" | "image" | "reset"
            ));
    if is_button_control {
        return classify_click(facts);
    }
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
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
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

    #[test]
    fn french_german_italian_phrase_table() {
        let cases: &[(&str, ActionFacts, Option<ActionClass>)] = &[
            // French
            ("fr payer", button("Payer 49 €"), Some(ActionClass::Pay)),
            (
                "fr acheter",
                button("Acheter maintenant"),
                Some(ActionClass::Pay),
            ),
            (
                "fr valider commande",
                button("Valider la commande"),
                Some(ActionClass::Pay),
            ),
            ("fr regler", button("Régler"), Some(ActionClass::Pay)),
            ("fr sabonner", button("S'abonner"), Some(ActionClass::Pay)),
            (
                "fr supprimer",
                button("Supprimer le compte"),
                Some(ActionClass::Delete),
            ),
            ("fr effacer", button("Effacer"), Some(ActionClass::Delete)),
            (
                "fr fermer compte",
                button("Fermer le compte"),
                Some(ActionClass::Delete),
            ),
            ("fr envoyer", button("Envoyer"), Some(ActionClass::Send)),
            ("fr publier", button("Publier"), Some(ActionClass::Send)),
            ("fr repondre", button("Répondre"), Some(ActionClass::Send)),
            ("fr partager", button("Partager"), Some(ActionClass::Send)),
            ("fr file picker ignored", button("Envoyer un fichier"), None),
            ("fr neutral", button("Suivant"), None),
            // German
            (
                "de bezahlen",
                button("Jetzt bezahlen"),
                Some(ActionClass::Pay),
            ),
            ("de kaufen", button("Kaufen"), Some(ActionClass::Pay)),
            (
                "de bestellen",
                button("Zahlungspflichtig bestellen"),
                Some(ActionClass::Pay),
            ),
            ("de zur kasse", button("Zur Kasse"), Some(ActionClass::Pay)),
            (
                "de abschliessen eszett",
                button("Bestellung abschließen"),
                Some(ActionClass::Pay),
            ),
            (
                "de uberweisen",
                button("Überweisen"),
                Some(ActionClass::Pay),
            ),
            ("de loschen", button("Löschen"), Some(ActionClass::Delete)),
            (
                "de entfernen",
                button("Entfernen"),
                Some(ActionClass::Delete),
            ),
            (
                "de konto schliessen",
                button("Konto schließen"),
                Some(ActionClass::Delete),
            ),
            ("de senden", button("Senden"), Some(ActionClass::Send)),
            (
                "de abschicken",
                button("Abschicken"),
                Some(ActionClass::Send),
            ),
            (
                "de veroffentlichen",
                button("Veröffentlichen"),
                Some(ActionClass::Send),
            ),
            ("de antworten", button("Antworten"), Some(ActionClass::Send)),
            ("de teilen", button("Teilen"), Some(ActionClass::Send)),
            ("de file picker ignored", button("Datei senden"), None),
            ("de neutral", button("Weiter"), None),
            // Italian
            ("it paga", button("Paga ora"), Some(ActionClass::Pay)),
            ("it pagare", button("Pagare"), Some(ActionClass::Pay)),
            ("it acquista", button("Acquista"), Some(ActionClass::Pay)),
            (
                "it conferma ordine",
                button("Conferma ordine"),
                Some(ActionClass::Pay),
            ),
            ("it abbonati", button("Abbonati"), Some(ActionClass::Pay)),
            ("it elimina", button("Elimina"), Some(ActionClass::Delete)),
            (
                "it cancella",
                button("Cancella account"),
                Some(ActionClass::Delete),
            ),
            ("it rimuovi", button("Rimuovi"), Some(ActionClass::Delete)),
            ("it invia", button("Invia"), Some(ActionClass::Send)),
            ("it pubblica", button("Pubblica"), Some(ActionClass::Send)),
            ("it rispondi", button("Rispondi"), Some(ActionClass::Send)),
            ("it condividi", button("Condividi"), Some(ActionClass::Send)),
            ("it file picker ignored", button("Invia file"), None),
            ("it neutral cancel", button("Annulla"), None),
            ("it neutral sort", button("Ordina per prezzo"), None),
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
    fn iframe_ref_and_button_inputs_classify_safely() {
        let iframe = ActionFacts {
            tag: "iframe".into(),
            ..Default::default()
        };
        assert_eq!(classify_click(&iframe), Some(ActionClass::Submit));
        assert_eq!(classify_fill(&iframe, " ", true), Some(ActionClass::Submit));

        for itype in ["submit", "button", "image", "reset"] {
            let btn = ActionFacts {
                tag: "input".into(),
                input_type: itype.into(),
                role: "button".into(),
                name: "Pay $10".into(),
                ..Default::default()
            };
            assert_eq!(classify_fill(&btn, "Next", false), Some(ActionClass::Pay));
            assert_eq!(classify_fill(&btn, " ", true), Some(ActionClass::Pay));
        }

        let card_facts = ActionFacts {
            tag: "button".into(),
            role: "button".into(),
            name: "Pay $500 Next".into(),
            visible_name: "Pay $500".into(),
            ..Default::default()
        };
        assert_eq!(card_facts.card_label(), "Pay $500");
        assert_eq!(classify_click(&card_facts), Some(ActionClass::Pay));
    }

    #[test]
    fn prelude_span_in_button_iframe_obscured_and_ordinary_filling() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this._text = text; this.value = attrs.value || '';
    this.type = attrs.type || (this.tagName === 'BUTTON' ? 'button' : '');
    this.id = attrs.id || ''; this.checked = attrs.checked === 'true';
    this.isContentEditable = attrs.contenteditable === 'true';
    this.ownerDocument = null; this.focused = false; this.dispatched = [];
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  get textContent() { return this.children.length ? (this._text + this.children.map(c => c.textContent).join(' ')) : this._text; }
  set textContent(v) { this._text = String(v); }
  get innerText() { return this.textContent; }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === 'type') this.type = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 20, y: 20, width: 100, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.focused = true; this.ownerDocument.activeElement = this; }
  click() { if (this.tagName === 'INPUT' && this.type === 'checkbox') this.checked = !this.checked; }
  contains(o) { return o === this || this.children.some(c => c.contains(o)); }
  closest(sel) {
    let cur = this;
    while (cur) {
      if (sel === 'select' && cur.tagName === 'SELECT') return cur;
      if (sel.startsWith('[contenteditable]') && cur.isContentEditable) return cur;
      cur = cur.parentElement;
    }
    return null;
  }
  dispatchEvent(ev) { this.dispatched.push(ev.type); return true; }
  addEventListener() {}
  setSelectionRange() {}
}

let hitStack = [];
const byId = new Map();
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById(id) { return byId.get(id) || null; },
  elementsFromPoint() { return hitStack; },
  createRange() { return { selectNodeContents() {} }; },
  execCommand(cmd, _, val) { if (cmd === 'insertText' && doc.activeElement) doc.activeElement.textContent = val; },
  addEventListener() {},
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;

// 1) Allowed button with nested <span>
const okBtn = body.appendChild(new El('button', { type: 'button' }, ''));
const innerSpan = okBtn.appendChild(new El('span', {}, 'Next'));

// 2) Container wrapping a cross-origin <iframe>
const wrap = body.appendChild(new El('div', { role: 'region', 'aria-label': 'Card box' }));
const frame = wrap.appendChild(new El('iframe', { src: 'https://pay.stripe.com/frame' }));

// 3) Button with <svg><title>Delete item</title></svg> and aria-label mismatch
const svgBtn = body.appendChild(new El('button', { type: 'button', 'aria-label': 'Close' }, ''));
const svg = svgBtn.appendChild(new El('svg', {}, ''));
svg.tagName = 'svg';
const svgTitle = svg.appendChild(new El('title', {}, 'Delete item'));
svgTitle.tagName = 'title';

// 4) Label with neutral text pointing to Pay button (F3 keeps both names)
const targetPay = body.appendChild(new El('button', { id: 'p2', type: 'button' }, 'Pay $500'));
byId.set('p2', targetPay);
const neutralLbl = body.appendChild(new El('label', { for: 'p2', tabindex: '0' }, 'Continue'));
neutralLbl.control = targetPay;

// 5) Ordinary inputs + button inputs
const textIn = body.appendChild(new El('input', { type: 'text', 'aria-label': 'Name' }));
const searchIn = body.appendChild(new El('input', { type: 'search', 'aria-label': 'Query' }));
const checkIn = body.appendChild(new El('input', { type: 'checkbox', 'aria-label': 'Agree' }));
const selEl = body.appendChild(new El('select', { 'aria-label': 'Country', value: 'us' }));
const ceEl = body.appendChild(new El('div', { contenteditable: 'true', 'aria-label': 'Notes' }, 'old'));
const imgIn = body.appendChild(new El('input', { type: 'image', alt: 'Pay' }));
const resetIn = body.appendChild(new El('input', { type: 'reset', value: 'Reset' }));

const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click: El.prototype.click, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: class { constructor(t) { this.type = t; } },
  PointerEvent: class { constructor(t) { this.type = t; } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  getSelection: () => ({ removeAllRanges() {}, addRange() {} }),
  addEventListener() {},
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const findRef = (pred) => {
  const n = snap.value.nodes.find(pred);
  if (!n) throw new Error('missing node in ' + JSON.stringify(snap.value.nodes));
  return n.ref_id;
};

// A) Click on span inside allowed button still works
const okRef = findRef(n => n.role === 'button' && n.name === 'Next');
const okFacts = drv.actionFacts(okRef).value;
hitStack = [innerSpan, okBtn];
const okPrep = drv.prepareTrusted(okRef, okFacts);
if (!okPrep.ok) throw new Error('span inside button should pass prepareTrusted: ' + JSON.stringify(okPrep));
drv.disarmTrusted();

// B) Point landing on alien IFRAME fails with obscured:iframe
const wrapRef = findRef(n => n.role === 'region');
const wrapFacts = drv.actionFacts(wrapRef).value;
hitStack = [frame, wrap];
const framePrep = drv.prepareTrusted(wrapRef, wrapFacts);
if (framePrep.ok || framePrep.error !== 'obscured:iframe') {
  throw new Error('expected obscured:iframe, got ' + JSON.stringify(framePrep));
}

// C) SVG title + aria-label mismatch
const svgRef = findRef(n => n.role === 'button' && n.name === 'Close');
const svgFacts = drv.actionFacts(svgRef).value;
if (!svgFacts.name.includes('Delete item') || !svgFacts.name.includes('Close')) {
  throw new Error('svg title facts missing parts: ' + JSON.stringify(svgFacts));
}
if (svgFacts.visible_name !== 'Delete item') {
  throw new Error('visible_name should prefer visible/svg title over aria-label: ' + JSON.stringify(svgFacts));
}

// D) Neutral label for Pay button keeps both names and takes button facts
const lblRef = findRef(n => n.role === 'generic' && n.name === 'Continue');
const lblFacts = drv.actionFacts(lblRef).value;
if (lblFacts.tag !== 'button' || !lblFacts.name.includes('Continue') || !lblFacts.name.includes('Pay $500')) {
  throw new Error('label for button must inherit button facts and keep both names: ' + JSON.stringify(lblFacts));
}

// E) image & reset inputs refused with not_actionable:unsupported in fill and focusTrusted
for (const nm of ['Pay', 'Reset']) {
  const r = findRef(n => n.role === 'button' && n.name === nm);
  const f = drv.actionFacts(r).value;
  hitStack = [];
  const rf = drv.fill(r, 'x', f);
  const rt = drv.focusTrusted(r, f);
  if (rf.ok || rf.error !== 'not_actionable:unsupported') throw new Error('fill must refuse ' + nm + ': ' + JSON.stringify(rf));
  if (rt.ok || rt.error !== 'not_actionable:unsupported') throw new Error('focusTrusted must refuse ' + nm + ': ' + JSON.stringify(rt));
}

// F) Ordinary text, search, checkbox, select, contenteditable filling still works (synthetic & trusted)
hitStack = [textIn];
const textRef = findRef(n => n.role === 'textbox' && n.name === 'Name');
if (!drv.fill(textRef, 'Alice', drv.actionFacts(textRef).value).ok) throw new Error('text fill failed');
if (!drv.focusTrusted(textRef, drv.actionFacts(textRef).value).ok) throw new Error('text focusTrusted failed');
drv.disarmTrusted();

hitStack = [searchIn];
const searchRef = findRef(n => n.role === 'searchbox' && n.name === 'Query');
if (!drv.fill(searchRef, 'rust', drv.actionFacts(searchRef).value).ok) throw new Error('search fill failed');
if (!drv.focusTrusted(searchRef, drv.actionFacts(searchRef).value).ok) throw new Error('search focusTrusted failed');
drv.disarmTrusted();

hitStack = [checkIn];
const checkRef = findRef(n => n.role === 'checkbox' && n.name === 'Agree');
const checkRes = drv.fill(checkRef, 'true', drv.actionFacts(checkRef).value);
if (!checkRes.ok || checkRes.value.readback !== 'true') throw new Error('checkbox fill failed: ' + JSON.stringify(checkRes));

hitStack = [selEl];
const selRef = findRef(n => n.role === 'listbox' && n.name === 'Country');
const selRes = drv.fill(selRef, 'br', drv.actionFacts(selRef).value);
if (!selRes.ok || selRes.value.readback !== 'br') throw new Error('select fill failed: ' + JSON.stringify(selRes));

hitStack = [ceEl];
const ceRef = findRef(n => n.role === 'textbox' && n.name === 'Notes');
const ceRes = drv.fill(ceRef, 'hello world', drv.actionFacts(ceRef).value);
if (!ceRes.ok || ceRes.value.readback !== 'hello world') throw new Error('contenteditable fill failed: ' + JSON.stringify(ceRes));
if (!drv.focusTrusted(ceRef, drv.actionFacts(ceRef).value).ok) throw new Error('contenteditable focusTrusted failed');
drv.disarmTrusted();

console.log('ORDINARY_AND_HIT_OK');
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
            "prelude test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("ORDINARY_AND_HIT_OK"));
    }

    #[test]
    fn prelude_trusted_guard_blocks_swapped_allows_elsewhere_and_disarms() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.value = attrs.value || ''; this.type = attrs.type || (this.tagName === 'BUTTON' ? 'button' : '');
    this.ownerDocument = null; this.onfocus = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === 'type') this.type = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 100, y: 100, width: 100, height: 40 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.ownerDocument.activeElement = this; if (this.onfocus) this.onfocus(); }
  contains(o) { return o === this || this.children.some(c => c.contains(o)); }
  closest() { return null; }
  dispatchEvent() { return true; }
  addEventListener() {}
  setSelectionRange() {}
}

let nowMs = 10000;
const timers = [];
const listeners = new Map();
let hitStack = [];
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return hitStack; },
  addEventListener() {},
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const nextBtn = body.appendChild(new El('button', { type: 'button' }, 'Next'));
const nextSpan = nextBtn.appendChild(new El('span', {}, 'Next'));
const payBtn = body.appendChild(new El('button', { type: 'button' }, 'Pay $500'));
const inputEl = body.appendChild(new El('input', { type: 'text', 'aria-label': 'Note' }));

class FakeDate extends Date {
  static now() { return nowMs; }
}
class FakeEvent {
  constructor(type, target, opts = {}) {
    this.type = type;
    this.target = target;
    this.isTrusted = opts.isTrusted !== false;
    this.clientX = opts.clientX ?? 150;
    this.clientY = opts.clientY ?? 120;
    this.defaultPrevented = false;
    this.stopped = false;
  }
  composedPath() { return [this.target]; }
  preventDefault() { this.defaultPrevented = true; }
  stopImmediatePropagation() { this.stopped = true; }
}

const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL, Date: FakeDate,
  setTimeout(fn, ms) { const t = { fn, at: nowMs + ms, cleared: false }; timers.push(t); return t; },
  clearTimeout(t) { if (t) t.cleared = true; },
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: FakeEvent, PointerEvent: FakeEvent, Event: FakeEvent,
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  addEventListener(type, fn, capture) {
    if (!capture) return;
    if (!listeners.has(type)) listeners.set(type, []);
    listeners.get(type).push(fn);
  },
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win;

const fireCapture = (ev) => {
  for (const fn of (listeners.get(ev.type) || [])) fn(ev);
  return ev;
};

vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const refOf = (role, name) => snap.value.nodes.find(n => n.role === role && n.name === name).ref_id;
const nextRef = refOf('button', 'Next');
const nextFacts = drv.actionFacts(nextRef).value;
const inputRef = refOf('textbox', 'Note');
const inputFacts = drv.actionFacts(inputRef).value;

// 1) Arm guard on nextBtn (center is 150, 120)
hitStack = [nextSpan, nextBtn];
if (!drv.prepareTrusted(nextRef, nextFacts).ok) throw new Error('prepareTrusted failed');

// 1a) Approved click on span inside nextBtn at (150, 120) passes untouched
const okEv = fireCapture(new FakeEvent('click', nextSpan, { clientX: 150, clientY: 120 }));
if (okEv.defaultPrevented || okEv.stopped) throw new Error('guard blocked approved span click');

// 1b) Real user click elsewhere (e.g. 300, 300) passes untouched even if hitting payBtn
const userEv = fireCapture(new FakeEvent('click', payBtn, { clientX: 300, clientY: 300 }));
if (userEv.defaultPrevented || userEv.stopped) throw new Error('guard blocked real user click elsewhere');

// 1c) Swapped target at approved point (151, 121, within 2 px) IS blocked and recorded
const swapEv = fireCapture(new FakeEvent('mousedown', payBtn, { clientX: 151, clientY: 121 }));
if (!swapEv.defaultPrevented || !swapEv.stopped) throw new Error('guard failed to block swapped target');
if (!drv.trustedHit().value.blocked) throw new Error('trustedHit must report blocked:true');
if (!drv.disarmTrusted().value.blocked) throw new Error('disarmTrusted must report blocked:true');
// 1d) The hit is not done on mousedown: a swap before the click is still blocked
const own = {};
nextBtn.addEventListener = (t, fn) => { own[t] = fn; };
hitStack = [nextBtn];
const arm = () => { if (!drv.prepareTrusted(nextRef, nextFacts).ok || !drv.armTrusted(nextRef).ok) throw new Error('arm failed'); };
arm();
own.mousedown(fireCapture(new FakeEvent('mousedown', nextBtn)));
const half = drv.trustedHit().value;
if (!half.hit || half.done || half.blocked) throw new Error('mousedown alone must not be done: ' + JSON.stringify(half));
const lateSwap = fireCapture(new FakeEvent('click', payBtn));
if (!lateSwap.defaultPrevented || !drv.trustedHit().value.blocked) throw new Error('swap between mousedown and click not blocked');
arm();
own.mousedown(fireCapture(new FakeEvent('mousedown', nextBtn)));
fireCapture(new FakeEvent('click', nextBtn));
if (!drv.trustedHit().value.done) throw new Error('approved click must be done');
drv.disarmTrusted();


// 2) Guard disarms after 1 s: after 1000 ms, even a click at (150, 120) on payBtn passes
hitStack = [nextBtn];
if (!drv.prepareTrusted(nextRef, nextFacts).ok) throw new Error('re-arm failed');
nowMs += 1000;
for (const t of timers) { if (!t.cleared && t.at <= nowMs) t.fn(); }
const after1s = fireCapture(new FakeEvent('click', payBtn, { clientX: 150, clientY: 120 }));
if (after1s.defaultPrevented || after1s.stopped) throw new Error('guard stayed armed after 1 s');

// 3) Guard disarms after failure (failed prepareTrusted clears any prior guard)
hitStack = [nextBtn];
if (!drv.prepareTrusted(nextRef, nextFacts).ok) throw new Error('re-arm 2 failed');
nextBtn.textContent = 'Pay $500'; nextBtn.innerText = 'Pay $500';
const failPrep = drv.prepareTrusted(nextRef, nextFacts);
if (failPrep.ok || failPrep.error !== 'action_changed') throw new Error('expected action_changed');
const afterFail = fireCapture(new FakeEvent('click', payBtn, { clientX: 150, clientY: 120 }));
if (afterFail.defaultPrevented || afterFail.stopped) throw new Error('guard stayed armed after failure');
nextBtn.textContent = 'Next'; nextBtn.innerText = 'Next';

// 4) Trusted typing guard blocks keydown if focus moved to payBtn
hitStack = [inputEl];
if (!drv.focusTrusted(inputRef, inputFacts).ok) throw new Error('focusTrusted failed');
const okKey = fireCapture(new FakeEvent('keydown', inputEl));
if (okKey.defaultPrevented || okKey.stopped) throw new Error('guard blocked approved keydown');
const badKey = fireCapture(new FakeEvent('keydown', payBtn));
if (!badKey.defaultPrevented || !badKey.stopped) throw new Error('guard did not block keydown on payBtn');
if (!drv.disarmTrusted().value.blocked) throw new Error('disarmTrusted must report blocked keydown');

// 5) Post-focus TOCTOU refused in synthetic click and fill as well as focusTrusted
nextBtn.onfocus = () => { nextBtn.textContent = 'Pay $500'; nextBtn.innerText = 'Pay $500'; };
hitStack = [nextBtn];
const synClick = drv.click(nextRef, nextFacts);
if (synClick.ok || synClick.error !== 'action_changed') throw new Error('synthetic click missed post-focus mutation: ' + JSON.stringify(synClick));
nextBtn.onfocus = null; nextBtn.textContent = 'Next'; nextBtn.innerText = 'Next';

inputEl.onfocus = () => { inputEl.setAttribute('aria-label', 'Card number'); };
hitStack = [inputEl];
const synFill = drv.fill(inputRef, 'abc', inputFacts);
if (synFill.ok || synFill.error !== 'action_changed') throw new Error('synthetic fill missed post-focus mutation: ' + JSON.stringify(synFill));
inputEl.setAttribute('aria-label', 'Note');
const trFocus = drv.focusTrusted(inputRef, inputFacts);
if (trFocus.ok || trFocus.error !== 'action_changed') throw new Error('focusTrusted missed post-focus mutation: ' + JSON.stringify(trFocus));

console.log('GUARD_AND_TOCTOU_OK');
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
            "guard node test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("GUARD_AND_TOCTOU_OK"));
    }

    // ---- Second adversarial review proofs (05-06) ----

    #[test]
    fn adversarial2_capture_guard_misses_pointerdown_and_iframe_shift() {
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
  getBoundingClientRect() { return this._rect ? this._rect() : { x: 100, y: 100, width: 100, height: 40 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() {}
  contains(o) { return o === this; }
  closest() { return null; }
  addEventListener() {}
}
let hitStack = [];
const doc = {
  nodeType: 9, baseURI: 'https://shop.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return this && this.hits ? this.hits() : hitStack; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const nextBtn = body.appendChild(new El('button', { type: 'button' }, 'Next'));
const payBtn = body.appendChild(new El('button', { type: 'button' }, 'Pay $500'));
const captureListeners = {};
class FakeEvent {
  constructor(type, target, opts = {}) {
    this.type = type; this.target = target; this.isTrusted = true;
    this.clientX = opts.clientX !== undefined ? opts.clientX : 150;
    this.clientY = opts.clientY !== undefined ? opts.clientY : 120;
    this.defaultPrevented = false; this.stopped = false;
  }
  composedPath() { return [this.target, body, doc, win]; }
  preventDefault() { this.defaultPrevented = true; }
  stopImmediatePropagation() { this.stopped = true; }
}
const win = {
  document: doc, location: { href: 'https://shop.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL, Date, Math, Number,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  Event: FakeEvent,
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  addEventListener(type, fn, capture) { if (capture) (captureListeners[type] ||= []).push(fn); },
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win; win.top = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const nextRef = snap.value.nodes.find(n => n.role === 'button' && n.name === 'Next').ref_id;
const nextFacts = drv.actionFacts(nextRef).value;
hitStack = [nextBtn];
if (!drv.prepareTrusted(nextRef, nextFacts).ok) throw new Error('prepareTrusted failed');

const fire = (ev) => { for (const fn of (captureListeners[ev.type] || [])) fn(ev); return ev; };

// 1) pointerdown fires before mousedown on real clicks, yet GUARD_EVENTS omits pointerdown.
const ptrDown = fire(new FakeEvent('pointerdown', payBtn, { clientX: 150, clientY: 120 }));
const ptrUp = fire(new FakeEvent('pointerup', payBtn, { clientX: 150, clientY: 120 }));
if (!ptrDown.defaultPrevented || !ptrDown.stopped) {
  throw new Error('VULN: capture guard missed trusted pointerdown on swapped payBtn');
}
if (!ptrUp.defaultPrevented || !ptrUp.stopped) {
  throw new Error('VULN: capture guard missed trusted pointerup on swapped payBtn');
}

// 2) Same-origin iframe shifts by 10 px after prepareTrusted: frame-local clientY moves from
//    20 -> 30 (> 2 px) while the posted top-level viewport point stays at (150, 120).
let frameY = 100;
const frameListeners = {};
const frameDoc = {
  nodeType: 9, baseURI: 'https://shop.example/frame', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  hits: () => frameHitStack,
};
let frameHitStack = [];
const frameBody = new El('body'); frameBody.ownerDocument = frameDoc; frameDoc.body = frameBody; frameDoc.documentElement = frameBody;
const fNext = frameBody.appendChild(new El('button', { type: 'button' }, 'Next'));
const fPay = frameBody.appendChild(new El('button', { type: 'button' }, 'Pay $500'));
fNext._rect = () => ({ x: 100, y: 0, width: 100, height: 40 });
fPay._rect = () => ({ x: 100, y: 0, width: 100, height: 40 });
const iframeEl = body.appendChild(new El('iframe', {}));
iframeEl.clientLeft = 0; iframeEl.clientTop = 0;
iframeEl._rect = () => ({ x: 0, y: frameY, width: 400, height: 200 });
iframeEl.contentDocument = frameDoc;
const frameWin = {
  document: frameDoc, parent: win, top: win, frameElement: iframeEl,
  innerWidth: 400, innerHeight: 200,
  addEventListener(type, fn, capture) { if (capture) (frameListeners[type] ||= []).push(fn); },
};
frameDoc.defaultView = frameWin;
const snap2 = drv.snapshot();
const fNextRef = snap2.value.nodes.find(n => n.role === 'button' && n.name === 'Next' && n.ref_id !== nextRef).ref_id;
const fNextFacts = drv.actionFacts(fNextRef).value;
hitStack = [iframeEl];
frameHitStack = [fNext];
if (!drv.prepareTrusted(fNextRef, fNextFacts).ok) throw new Error('prepareTrusted in iframe failed');
// Shift the iframe up by 10 px: top-level point (150, 120) now lands at frame-local (150, 30).
frameY = 90;
const shiftedClick = new FakeEvent('click', fPay, { clientX: 150, clientY: 30 });
shiftedClick.view = frameWin;
for (const fn of (frameListeners['click'] || [])) fn(shiftedClick);
if (!shiftedClick.defaultPrevented || !shiftedClick.stopped) {
  throw new Error('VULN: capture guard bypassed by >2px iframe coordinate shift onto payBtn');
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
            "capture guard bypassed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn adversarial2_false_refusal_checkbox_inside_label_and_contenteditable_with_link() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.value = attrs.value || ''; this.type = attrs.type || '';
    this.isContentEditable = attrs.contenteditable === 'true';
    this.ownerDocument = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 140, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.ownerDocument.activeElement = this; }
  contains(o) { return o === this || this.children.some(c => c.contains(o)); }
  closest(sel) {
    if (sel.includes('contenteditable') && this.isContentEditable) return this;
    return this.parentElement ? this.parentElement.closest(sel) : null;
  }
  querySelector(sel) {
    if (sel.includes('input')) return this.children.find(c => c.tagName === 'INPUT') || null;
    return null;
  }
  dispatchEvent() { return true; }
  addEventListener() {}
}
let hitStack = [];
const doc = {
  nodeType: 9, baseURI: 'https://app.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return hitStack; },
  createRange() { return { selectNodeContents() {} }; },
  execCommand(cmd, _, val) { if (cmd === 'insertText' && this.activeElement) this.activeElement.textContent = val; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
// 1) Ordinary <label><input type="checkbox"> Remember me</label>
const lbl = body.appendChild(new El('label', { tabindex: '0' }, 'Remember me'));
const cb = lbl.appendChild(new El('input', { type: 'checkbox' }));
lbl.control = cb;
// 2) Ordinary contenteditable editor containing a link at its centre
const editor = body.appendChild(new El('div', { contenteditable: 'true', role: 'textbox', 'aria-label': 'Notes' }, 'See link'));
const link = editor.appendChild(new El('a', { href: 'https://example.com' }, 'link'));

const win = {
  document: doc, location: { href: 'https://app.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL, Date, Math, Number,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: class { constructor(t) { this.type = t; } },
  PointerEvent: class { constructor(t) { this.type = t; } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  getSelection: () => ({ removeAllRanges() {}, addRange() {} }),
  addEventListener() {},
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win; win.top = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const lblRef = snap.value.nodes.find(n => n.role === 'generic' && n.name === 'Remember me').ref_id;
const edRef = snap.value.nodes.find(n => n.role === 'textbox' && n.name === 'Notes').ref_id;

// Clicking the label when centre hits its own checkbox child must NOT fail with action_changed.
hitStack = [cb, lbl];
const rLbl = drv.click(lblRef, drv.actionFacts(lblRef).value);
if (!rLbl.ok) throw new Error('FALSE REFUSAL on <label><input type="checkbox">: ' + JSON.stringify(rLbl));

// Typing in contenteditable when centre hits a child <a> must NOT fail with action_changed.
hitStack = [link, editor];
const rEd = drv.fill(edRef, 'Updated notes', drv.actionFacts(edRef).value);
if (!rEd.ok) throw new Error('FALSE REFUSAL on contenteditable with <a>: ' + JSON.stringify(rEd));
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
            "false refusal on ordinary label/contenteditable:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn adversarial2_false_refusal_search_box_dropdown_and_placeholder_on_focus() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.value = attrs.value || ''; this.type = attrs.type || '';
    this.ownerDocument = null; this.onfocus = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 200, height: 32 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.ownerDocument.activeElement = this; if (this.onfocus) this.onfocus(); }
  contains(o) { return o === this; }
  closest() { return null; }
  dispatchEvent() { return true; }
  addEventListener() {}
}
let hitStack = [];
const doc = {
  nodeType: 9, baseURI: 'https://search.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return hitStack; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const search = body.appendChild(new El('input', { type: 'search', placeholder: 'Search' }));
search.placeholder = 'Search';
// Ordinary UX: focusing a search box updates its placeholder hint (no aria-label).
search.onfocus = () => {
  search.setAttribute('placeholder', 'Type to search...');
  search.placeholder = 'Type to search...';
};
const win = {
  document: doc, location: { href: 'https://search.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL, Date, Math, Number,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  Event: class { constructor(t) { this.type = t; } },
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  addEventListener() {},
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win; win.top = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const snap = drv.snapshot();
const searchRef = snap.value.nodes.find(n => n.role === 'searchbox').ref_id;
hitStack = [search];
const r = drv.fill(searchRef, 'rust', drv.actionFacts(searchRef).value);
if (!r.ok) throw new Error('FALSE REFUSAL on search box that updates placeholder on focus: ' + JSON.stringify(r));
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
            "false refusal on search box focus:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn adversarial2_joined_names_exceed_plain_label_tokens_bypass() {
        // Joining visible text ("Pay") + aria-label ("Continue to next step") produces 5 tokens,
        // exceeding PLAIN_LABEL_TOKENS (4) so is_button_like returns false on a <div> button.
        let div_btn = ActionFacts {
            tag: "div".into(),
            role: "generic".into(),
            name: "Pay Continue to next step".into(),
            visible_name: "Pay".into(),
            ..Default::default()
        };
        assert_eq!(
            classify_click(&div_btn),
            Some(ActionClass::Pay),
            "joining aria-label with visible text must not push a <div> Pay button past PLAIN_LABEL_TOKENS"
        );
    }

    #[test]
    fn adversarial2_fill_on_contenteditable_role_button_bypasses_gate() {
        // `classify_fill` checks tag == "button" but not role == "button", so `type`
        // can overwrite a contenteditable role="button" from "Pay $500" to "Next" with no gate.
        let ce_btn = ActionFacts {
            tag: "div".into(),
            role: "button".into(),
            name: "Pay $500".into(),
            visible_name: "Pay $500".into(),
            multiline: true,
            ..Default::default()
        };
        assert_eq!(
            classify_fill(&ce_btn, "Next", false),
            Some(ActionClass::Pay),
            "type on a contenteditable role=\"button\" must classify like a click on it"
        );
    }

    #[test]
    fn ordinary_label_editor_link_search_and_role_button_trusted_and_synthetic() {
        let harness = r#"
const fs = require('fs');
const vm = require('vm');
const src = fs.readFileSync(process.argv[1], 'utf8');
class El {
  constructor(tag, attrs = {}, text = '') {
    this.nodeType = 1; this.tagName = tag.toUpperCase(); this.attrs = {};
    this.children = []; this.parentElement = null; this.parentNode = null;
    this.isConnected = true; this.textContent = text; this.innerText = text;
    this.value = attrs.value || ''; this.type = attrs.type || '';
    this.isContentEditable = attrs.contenteditable === 'true';
    this.placeholder = attrs.placeholder || '';
    this.ownerDocument = null; this.onfocus = null;
    for (const [k, v] of Object.entries(attrs)) this.attrs[k] = String(v);
  }
  appendChild(c) { c.parentElement = this; c.parentNode = this; c.ownerDocument = this.ownerDocument; this.children.push(c); return c; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === 'placeholder') this.placeholder = String(v); }
  getRootNode() { return this.ownerDocument; }
  getBoundingClientRect() { return { x: 10, y: 10, width: 140, height: 30 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  scrollIntoView() {}
  focus() { this.ownerDocument.activeElement = this; if (this.onfocus) this.onfocus(); }
  contains(o) { return o === this || this.children.some(c => c.contains(o)); }
  closest(sel) {
    if (sel.includes('contenteditable') && this.isContentEditable) return this;
    return this.parentElement ? this.parentElement.closest(sel) : null;
  }
  querySelector(sel) {
    if (sel.includes('input')) return this.children.find(c => c.tagName === 'INPUT') || null;
    return null;
  }
  dispatchEvent() { return true; }
  addEventListener() {}
  setSelectionRange() {}
}
let hitStack = [];
const captureListeners = {};
class FakeEvent {
  constructor(type, target, opts = {}) {
    this.type = type; this.target = target; this.isTrusted = true;
    this.clientX = opts.clientX !== undefined ? opts.clientX : 80;
    this.clientY = opts.clientY !== undefined ? opts.clientY : 25;
    this.defaultPrevented = false; this.stopped = false;
  }
  composedPath() { return [this.target, body, doc, win]; }
  preventDefault() { this.defaultPrevented = true; }
  stopImmediatePropagation() { this.stopped = true; }
}
const doc = {
  nodeType: 9, baseURI: 'https://app.example/', activeElement: null,
  body: null, documentElement: null,
  querySelectorAll() { return []; }, querySelector() { return null; },
  getElementById() { return null; },
  elementsFromPoint() { return hitStack; },
  createRange() { return { selectNodeContents() {} }; },
  execCommand(cmd, _, val) { if (cmd === 'insertText' && this.activeElement) this.activeElement.textContent = val; },
};
const body = new El('body'); body.ownerDocument = doc; doc.body = body; doc.documentElement = body;
const lbl = body.appendChild(new El('label', { tabindex: '0' }, 'Remember me'));
const cb = lbl.appendChild(new El('input', { type: 'checkbox' }));
lbl.control = cb;
const editor = body.appendChild(new El('div', { contenteditable: 'true', role: 'textbox', 'aria-label': 'Notes' }, 'See link'));
const link = editor.appendChild(new El('a', { href: 'https://example.com' }, 'link'));
const dropdown = body.appendChild(new El('div', { role: 'listbox' }, 'Suggestions'));
const search = body.appendChild(new El('input', { type: 'search', placeholder: 'Search' }));
const ceRoleBtn = body.appendChild(new El('div', { role: 'button', contenteditable: 'true' }, 'Pay $500'));
const nextBtn = body.appendChild(new El('button', { type: 'button' }, 'Next'));
const payBtn = body.appendChild(new El('button', { type: 'button' }, 'Pay $500'));

const win = {
  document: doc, location: { href: 'https://app.example/' },
  innerWidth: 1024, innerHeight: 768,
  Map, Set, WeakSet, String, Array, Object, URL, Date, Math, Number,
  MutationObserver: class { observe() {} },
  Element: { prototype: { getBoundingClientRect: El.prototype.getBoundingClientRect } },
  HTMLElement: { prototype: { click() {}, focus: El.prototype.focus } },
  HTMLInputElement: { prototype: {} }, HTMLTextAreaElement: { prototype: {} },
  Document: { prototype: { elementsFromPoint: doc.elementsFromPoint } },
  MouseEvent: FakeEvent, PointerEvent: FakeEvent, Event: FakeEvent,
  getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  getSelection: () => ({ removeAllRanges() {}, addRange() {} }),
  addEventListener(type, fn, capture) { if (capture) (captureListeners[type] ||= []).push(fn); },
};
Object.defineProperty(win.HTMLInputElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
Object.defineProperty(win.HTMLTextAreaElement.prototype, 'value', { set(v) { this.value = v; }, get() { return this.value; } });
doc.defaultView = win; win.window = win; win.top = win;
vm.runInNewContext(src, win);
const drv = win.__lume_page_driver;
const fire = (ev) => { for (const fn of (captureListeners[ev.type] || [])) fn(ev); return ev; };

const snap = drv.snapshot();
const findRef = (pred) => snap.value.nodes.find(pred).ref_id;
const lblRef = findRef(n => n.role === 'generic' && n.name === 'Remember me');
const edRef = findRef(n => n.role === 'textbox' && n.name === 'Notes');
const searchRef = findRef(n => n.role === 'searchbox');
const ceBtnRef = findRef(n => n.role === 'button' && n.name === 'Pay $500');
const nextRef = findRef(n => n.role === 'button' && n.name === 'Next');

// 1) Ordinary <label><input type="checkbox">: synthetic click AND trusted click + guard
hitStack = [cb, lbl];
const lblFacts = drv.actionFacts(lblRef).value;
if (!drv.click(lblRef, lblFacts).ok) throw new Error('synthetic click on label failed');
if (!drv.prepareTrusted(lblRef, lblFacts).ok) throw new Error('prepareTrusted on label failed');
if (!drv.armTrusted(lblRef, lblFacts).ok) throw new Error('armTrusted on label failed');
for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
  const ev = fire(new FakeEvent(t, cb));
  if (ev.defaultPrevented || ev.stopped) throw new Error('guard blocked trusted ' + t + ' on label checkbox');
}
if (drv.disarmTrusted().value.blocked) throw new Error('guard reported blocked on label checkbox');

// 2) Link inside contenteditable editor: synthetic fill AND trusted focusTrusted + guard
hitStack = [link, editor];
const edFacts = drv.actionFacts(edRef).value;
if (!drv.fill(edRef, 'hello', edFacts).ok) throw new Error('synthetic fill on editor with link failed');
if (!drv.focusTrusted(edRef, edFacts).ok) throw new Error('focusTrusted on editor with link failed');
const edKey = fire(new FakeEvent('keydown', link));
if (edKey.defaultPrevented || edKey.stopped) throw new Error('guard blocked trusted keydown in editor');
drv.disarmTrusted();

// 3) Search box: placeholder update + dropdown overlay on focus (synthetic) AND placeholder update (trusted)
const searchFacts = drv.actionFacts(searchRef).value;
search.onfocus = () => {
  search.setAttribute('placeholder', 'Type to search...');
  hitStack = [dropdown];
};
hitStack = [search];
if (!drv.fill(searchRef, 'rust', searchFacts).ok) throw new Error('synthetic fill on search box with dropdown+placeholder failed');

search.setAttribute('placeholder', 'Search');
search.onfocus = () => { search.setAttribute('placeholder', 'Type to search...'); };
hitStack = [search];
if (!drv.focusTrusted(searchRef, searchFacts).ok) throw new Error('focusTrusted on search box with placeholder change failed');
const sKey = fire(new FakeEvent('keydown', search));
if (sKey.defaultPrevented || sKey.stopped) throw new Error('guard blocked keydown after placeholder change');
drv.disarmTrusted();

// aria-label change on focus STILL fails with action_changed
search.onfocus = () => { search.setAttribute('aria-label', 'Card number'); };
hitStack = [search];
const ariaMut = drv.fill(searchRef, '4111', searchFacts);
if (ariaMut.ok || ariaMut.error !== 'action_changed') throw new Error('aria-label change must still fail: ' + JSON.stringify(ariaMut));

// 4) role="button" contenteditable refused in both fill and focusTrusted with not_actionable:unsupported
hitStack = [ceRoleBtn];
const ceBtnFacts = drv.actionFacts(ceBtnRef).value;
if (ceBtnFacts.name !== 'Pay $500') throw new Error('role=button contenteditable lost label: ' + JSON.stringify(ceBtnFacts));
const rFillBtn = drv.fill(ceBtnRef, 'Next', ceBtnFacts);
const rFocusBtn = drv.focusTrusted(ceBtnRef, ceBtnFacts);
if (rFillBtn.ok || rFillBtn.error !== 'not_actionable:unsupported') throw new Error('fill must refuse role=button: ' + JSON.stringify(rFillBtn));
if (rFocusBtn.ok || rFocusBtn.error !== 'not_actionable:unsupported') throw new Error('focusTrusted must refuse role=button: ' + JSON.stringify(rFocusBtn));

// 5) armTrusted repeats facts and hit check and returns action_changed when covered before post
hitStack = [nextBtn];
const nextFacts = drv.actionFacts(nextRef).value;
if (!drv.prepareTrusted(nextRef, nextFacts).ok) throw new Error('prepareTrusted nextBtn failed');
hitStack = [payBtn];
const armSwap = drv.armTrusted(nextRef, nextFacts);
if (armSwap.ok || armSwap.error !== 'action_changed') throw new Error('armTrusted must fail with action_changed on hit swap: ' + JSON.stringify(armSwap));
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
            "ordinary controls / role=button / armTrusted node test failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
