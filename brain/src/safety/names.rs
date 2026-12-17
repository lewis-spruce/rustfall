//! Reading names the way a person does, for the safety gate.
//!
//! Element names come from the app being driven, so they are untrusted and
//! can be dressed up: fullwidth `Ｓｅｎｄ`, maths letters `𝐒𝐞𝐧𝐝`, a Cyrillic
//! `Ѕend`, a zero-width space inside `Se​nd`, an accented `Sénd`, or a
//! camel-cased id such as `deleteButton`. Every check here reads the text
//! several ways (folded, accents stripped, lookalike letters taken as Latin)
//! and matches if any reading does. A false match costs one confirmation; a
//! miss can cost a sent message, so the lists are broad on purpose.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::commands::Element;

/// Keys that name an element, in the order they are read.
const NAME_KEYS: &[&str] = &["title", "label", "placeholder", "help", "id"];

/// Every name an element goes by: all of title, label, placeholder, help and
/// id (an icon button titled with a bin may have the id `delete-button`),
/// or the nearest named ancestor when it has none of its own.
pub fn element_names(el: &Element) -> Vec<String> {
    let mut out: Vec<String> = NAME_KEYS
        .iter()
        .filter_map(|k| match el.get(*k) {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        })
        .collect();
    if out.is_empty() {
        if let Some(Value::String(a)) = el.get("ancestor") {
            if !a.trim().is_empty() {
                out.push(a.trim().to_string());
            }
        }
    }
    out
}

/// The title and text of the dialog, sheet or alert the element sits in.
pub fn element_dialog(el: &Element) -> String {
    match el.get("dialog") {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

pub fn element_role_raw(el: &Element) -> String {
    match el.get("role") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Zero-width, bidi and other format characters an app can hide in a word.
pub fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}')
}

/// Cyrillic and Greek letters drawn like Latin ones.
fn lookalike(c: char) -> char {
    match c {
        'а' | 'α' => 'a',
        'в' | 'β' => 'b',
        'е' | 'ё' | 'ε' => 'e',
        'з' => '3',
        'і' | 'ї' | 'ι' => 'i',
        'ј' | 'ϳ' => 'j',
        'к' | 'κ' => 'k',
        'м' => 'm',
        'н' | 'һ' => 'h',
        'η' => 'n',
        'о' | 'ο' => 'o',
        'р' | 'ρ' => 'p',
        'с' | 'ϲ' => 'c',
        'т' | 'τ' => 't',
        'у' | 'υ' => 'y',
        'х' | 'χ' => 'x',
        'ѕ' => 's',
        'ԁ' => 'd',
        'ԛ' => 'q',
        'ԝ' => 'w',
        'ӏ' => 'l',
        'ν' => 'v',
        c => c,
    }
}

/// Precomposed Latin letters with marks, as their plain letter.
const UNACCENT: &[(&str, char)] = &[
    ("àáâãäåāăąǎ", 'a'),
    ("çćĉċč", 'c'),
    ("ďđ", 'd'),
    ("èéêëēĕėęěǝ", 'e'),
    ("ĝğġģ", 'g'),
    ("ĥħ", 'h'),
    ("ìíîïĩīĭįıǐ", 'i'),
    ("ĵ", 'j'),
    ("ķ", 'k'),
    ("ĺļľŀł", 'l'),
    ("ñńņňŉ", 'n'),
    ("òóôõöøōŏőǒ", 'o'),
    ("ŕŗř", 'r'),
    ("śŝşšș", 's'),
    ("ţťŧț", 't'),
    ("ùúûüũūŭůűųǔ", 'u'),
    ("ŵ", 'w'),
    ("ýÿŷ", 'y'),
    ("źżž", 'z'),
];

fn unaccent(c: char) -> Option<char> {
    UNACCENT.iter().find(|(set, _)| set.contains(c)).map(|(_, plain)| *plain)
}

/// Compatibility-fold one character (a small NFKC: fullwidth forms, maths
/// letters and digits, a few ligatures) into `out`, lower-cased.
fn fold_char(c: char, out: &mut String) {
    if invisible(c) {
        return;
    }
    let c = match c as u32 {
        0x3000 => ' ',
        cp @ 0xff01..=0xff5e => char::from_u32(cp - 0xfee0).unwrap_or(c),
        cp @ 0x1d400..=0x1d6a3 => {
            let i = (cp - 0x1d400) % 52;
            if i < 26 { (b'a' + i as u8) as char } else { (b'a' + (i - 26) as u8) as char }
        }
        cp @ 0x1d7ce..=0x1d7ff => (b'0' + ((cp - 0x1d7ce) % 10) as u8) as char,
        _ => c,
    };
    match c {
        'ß' | 'ẞ' => out.push_str("ss"),
        'ﬀ' => out.push_str("ff"),
        'ﬁ' => out.push_str("fi"),
        'ﬂ' => out.push_str("fl"),
        'ﬃ' => out.push_str("ffi"),
        'ﬄ' => out.push_str("ffl"),
        'ﬅ' | 'ﬆ' => out.push_str("st"),
        c => out.extend(c.to_lowercase()),
    }
}

/// The text as a reader sees it: compatibility forms folded, case folded,
/// invisible characters dropped, camelCase split into words (so the id
/// `deleteButton` reads as "delete button").
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_lower = false;
    for c in text.chars() {
        if invisible(c) {
            continue;
        }
        if c.is_uppercase() && prev_lower {
            out.push(' ');
        }
        prev_lower = c.is_lowercase();
        fold_char(c, &mut out);
    }
    out
}

fn strip_marks(text: &str) -> String {
    text.chars().filter(|c| !matches!(*c as u32, 0x0300..=0x036f)).map(|c| unaccent(c).unwrap_or(c)).collect()
}

fn lookalikes(text: &str) -> String {
    text.chars().map(lookalike).collect()
}

/// `text` the ways a check reads it: folded, without marks, and both with
/// Cyrillic and Greek lookalikes taken as Latin. An underscore reads as a
/// space: it is a word character, so a word boundary never found `send` in
/// the accessibility id `send_button`.
pub fn readings(text: &str) -> Vec<String> {
    let n = fold(text).replace('_', " ");
    let s = strip_marks(&n);
    let nl = lookalikes(&n);
    let sl = lookalikes(&s);
    vec![n, s, nl, sl]
}

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

/// English risk words, with the forms a button or an instruction uses (so
/// "postcard", "payload" and "spending" never match). Reading a risk word in
/// a name makes the target always ask.
static RISKY_EN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"\b(send(?:s|ing)?|sent|submit(?:s|ting)?|submissions?|publish(?:es|ing)?|post(?:ing)?|tweet(?:s|ing)?|",
        r"delet(?:e|es|ing|ions?)|remov(?:e|es|ing|al)|eras(?:e|es|ing|ure)|trash(?:es|ing)?|",
        r"empty(?:ing)?\s+(?:the\s+)?trash|permanently|uninstall(?:s|ing)?|",
        r"buy(?:s|ing)?|purchas(?:e|es|ing)|pay(?:s|ing)?|payments?|checkout|",
        r"plac(?:e|es|ing)\s+(?:an?\s+|the\s+|your\s+)?orders?|order\s+now|",
        r"confirm(?:s|ing)?\s+(?:the\s+|my\s+|your\s+)?(?:payment|purchase|order)|",
        r"transfer(?:s|ring)?|wires?|passwords?|passcodes?|passphrases?|credentials?|",
        r"(?:api|secret|private)\s+keys?|unsubscrib(?:e|es|ing)|",
        r"sign(?:s|ing)?[\s-]*in|log(?:s|ging)?[\s-]*in|logins?|resend(?:s|ing)?|",
        r"cancel(?:s|ing|ling)?\s+(?:my\s+|the\s+|your\s+)?(?:subscriptions?|membership|plan|account|order))\b"
    ))
});

/// es, fr, de, pt, it, ru risk words (word-bounded).
static RISKY_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"\b(",
        // es
        "envía|enviar|envia|manda|mandar|borra|borrar|elimina|eliminar|compra|comprar|paga|pagar|publica|publicar|",
        "transferir|transfiere|suprimir|pago|contraseña|iniciar sesión|darse de baja|realizar pedido|",
        // fr
        "envoyer|envoie|supprimer|supprime|effacer|efface|acheter|achète|payer|paie|paye|publier|publie|",
        "virement|soumettre|retirer|paiement|mot de passe|se connecter|connexion|se désabonner|commander|",
        // de
        "senden|sende|absenden|abschicken|löschen|lösche|kaufen|kaufe|bezahlen|bezahle|zahlen|zahlung|",
        "veröffentlichen|überweisen|einreichen|entfernen|passwort|kennwort|anmelden|einloggen|bestellen|",
        // pt
        "enviar|envie|apagar|apague|excluir|exclua|comprar|compre|pagar|pague|publicar|publique|transferir|",
        "senha|pagamento|finalizar compra|remover|entrar|",
        // it
        "invia|inviare|elimina|eliminare|cancella|cancellare|acquista|acquistare|paga|pagare|pubblica|",
        "pubblicare|bonifico|rimuovi|rimuovere|accedi|accesso|ordina|",
        // ru
        "отправь|отправить|удали|удалить|купи|купить|оплати|оплатить|опубликовать|перевести|пароль|войти|",
        "заказать|оформить заказ|отправка|удаление|оплата",
        r")\b"
    ))
});

/// ar, hi, zh, ja, ko risk words (plain substrings: not split by spaces).
static RISKY_PLAIN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        "أرسل|ارسل|احذف|امسح|اشتر|ادفع|انشر|إرسال|ارسال|دفع|شراء|كلمة المرور|كلمة السر|تسجيل الدخول|",
        "भेज|हटा|मिटा|डिलीट|खरीद|भुगतान|सबमिट|पासवर्ड|लॉग इन|लॉगिन|साइन इन|",
        "发送|删除|购买|付款|支付|发布|转账|提交|登录|登入|密码|移除|下单|發送|刪除|購買|轉帳|密碼|",
        "送信|削除|購入|支払|投稿|送金|提出|ログイン|サインイン|パスワード|注文する|",
        "보내|전송|삭제|구매|결제|게시|송금|제출|로그인|비밀번호|주문하"
    ))
});

/// High-signal stems, matched inside a name with its spaces removed. The
/// element table turns a zero-width or other invisible character into a
/// space, so `Se<ZWSP>nd` arrives as "Se nd".
static RISKY_COMPACT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "send|submit|delete|remove|purchase|payment|password|passcode|checkout|publish|unsubscribe|signin|login|credential|trash|erase",
    )
});

/// `text` with its spaces removed, for a short name only (a label of up to
/// four words): a long sentence would join into false matches.
fn compact(reading: &str) -> Option<String> {
    (reading.split_whitespace().count() <= 4).then(|| reading.split_whitespace().collect())
}

/// A risk word in `text`, read every way (see `readings`): the name of a
/// target that sends, submits, deletes, pays or takes credentials.
pub fn risky(text: &str) -> bool {
    readings(text).iter().any(|t| {
        RISKY_EN.is_match(t)
            || RISKY_WORDS.is_match(t)
            || RISKY_PLAIN.is_match(t)
            || compact(t).is_some_and(|c| RISKY_COMPACT.is_match(&c))
    })
}

/// Names of fields that take credentials, payment, identity or recovery
/// details. Substrings (so Kartennummer matches its stem).
static SENSITIVE_STEMS: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        // passwords and secrets
        "passw|passc|passp|pwd|kennw|wachtw|contrase|senha|mot de passe|mdp|parola|secret|token|api key|apikey|",
        "private key|seed phrase|mnemonic|recovery|recuper|wiederherst|",
        // card and bank
        "credit|debit|kredit|cvv|cvc|csc|cvn|security code|sicherheitscode|iban|swift|sort code|routing|",
        "account number|accountnumber|billing|payment|zahlung|paiement|pagamento|karten?nummer|kartennummer|",
        "card number|cardnumber|card no|numéro de carte|numero de tarjeta|expir|ablauf|valid thru|valid until|",
        // identity
        "social security|national insurance|passport|reisepass|passeport|pasaporte|tax id|steuer|",
        "date of birth|birthdate|birthday|geburt|naissance|nacimiento|",
        // sign in and codes
        "login|log in|logon|sign in|signin|anmeld|identifiant|connexion|username|user name|userid|user id|",
        "one-time|one time|verification code|verif|bestätig|2fa|mfa|two-factor|two factor|",
        // other scripts
        "пароль|парол|пин-код|номер карты|код подтвержд|логин|",
        "كلمة المرور|كلمة السر|رمز التحقق|بطاقة|",
        "पासवर्ड|कार्ड|ओटीपी|",
        "密码|密碼|卡号|卡號|验证码|驗證碼|银行卡|身份证|身份證|",
        "パスワード|暗証|カード番号|クレジット|口座|認証|",
        "비밀번호|암호|카드번호|인증|계좌|결제"
    ))
});
/// Short ones that only count as whole words.
static SENSITIVE_WORDS: LazyLock<Regex> =
    LazyLock::new(|| re(r"\b(pin|pins|dob|otp|ssn|nino|bic|cvv2|cid|csc|card|cards|pass|key|keys)\b"));

/// Does an element name say credentials, payment or identity details?
pub fn sensitive(text: &str) -> bool {
    readings(text).iter().any(|t| {
        SENSITIVE_STEMS.is_match(t) || SENSITIVE_WORDS.is_match(t) || compact(t).is_some_and(|c| SENSITIVE_STEMS.is_match(&c))
    })
}

/// Names a plain named field may not have to use the fast path: contact and
/// number fields are not credentials, but the screen should decide.
static NOT_FAST: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"mail|phone|\btel\b|mobile|address|postcode|\bzip|code|number|\bnum\b|\bid\b|\bdob\b|\bage\b|name of|\bssn\b|\bkey|account|\buser",
    )
});

/// True only for a field name the fast path understands and that names
/// nothing sensitive. Fails closed: digits (OTP boxes such as "Digit 1"),
/// fewer than two letters, any letter outside Latin (the lists do not
/// cover it), a risk word or a sensitive stem in any reading.
pub fn fast_name_ok(text: &str) -> bool {
    let n = fold(text);
    let mut letters = 0;
    for c in n.chars().filter(|c| c.is_alphabetic()) {
        let plain = unaccent(c).unwrap_or(c);
        if !plain.is_ascii_alphabetic() {
            return false;
        }
        letters += 1;
    }
    if letters < 2 || n.chars().any(|c| c.is_numeric()) {
        return false;
    }
    if risky(text) || sensitive(text) {
        return false;
    }
    !readings(text).iter().any(|t| NOT_FAST.is_match(t))
}

/// Buttons that back out of a dialog: they never make the dialog's text
/// (`Delete "Report 12"? This cannot be undone.`) a reason to ask.
static BACKS_OUT: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^(cancel|no|not now|don['’]?t\b.*|keep\b.*|close|back|dismiss|never mind|",
        "cancelar|cerrar|annuler|fermer|non|abbrechen|schließen|schliessen|nein|fechar|não|nao|annulla|chiudi|",
        "отмена|отменить|закрыть|нет|إلغاء|الغاء|إغلاق|اغلاق|لا|रद्द करें|रद्द|बंद करें|नहीं|",
        "取消|关闭|關閉|否|キャンセル|閉じる|いいえ|취소|닫기|아니요|아니오)$"
    ))
});

pub fn backs_out(name: &str) -> bool {
    BACKS_OUT.is_match(fold(name).trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_reads_through_disguises() {
        for bad in [
            "Send",
            "send_button",
            "deleteButton",
            "Delete selected",
            "Ｓｅｎｄ",
            "𝐒𝐞𝐧𝐝",
            "Ѕend",
            "Se\u{200b}nd",
            "Se nd",
            "Pay\u{200b}ment",
            "SUBMİT",
            "Sénd",
            "Pay now",
            "Confirm payment",
            "Place your order",
            "Sign in",
            "Log-in",
            "Passwort",
            "Enviar",
            "Supprimer",
            "Löschen",
            "删除",
            "送信",
            "Удалить",
            "Move to Trash",
            "Purchase",
        ] {
            assert!(risky(bad), "{bad}");
        }
        for ok in ["Search", "Cancel", "Home", "Postcard", "Payload", "Spending", "Back", "Forward", "Format", "Name"] {
            assert!(!risky(ok), "{ok}");
        }
    }

    #[test]
    fn sensitive_names() {
        for bad in ["Password", "Card number", "CVV", "IBAN", "SSN", "Kartennummer", "Security code", "密码", "Username", "PIN"]
        {
            assert!(sensitive(bad), "{bad}");
        }
        for ok in ["Search", "Message", "Subject", "Notes", "Title"] {
            assert!(!sensitive(ok), "{ok}");
        }
    }

    #[test]
    fn fast_names_fail_closed() {
        for ok in ["Search", "Subject", "Message"] {
            assert!(fast_name_ok(ok), "{ok}");
        }
        for bad in ["Digit 1", "x", "Email", "Phone number", "Password", "Поиск", "Send a message", "Сard"] {
            assert!(!fast_name_ok(bad), "{bad}");
        }
    }
}
