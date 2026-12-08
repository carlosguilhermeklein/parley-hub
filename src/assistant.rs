//! The reply assistant: on a click, the recent messages of one chat go to an
//! OpenAI-compatible endpoint (such as a LiteLLM proxy) with a knowledge
//! base, and the reply it suggests lands in the composer for a person to
//! read, change and send. Nothing is ever sent on its own.
//!
//! What leaves the computer is only text, cut to the last
//! [`RECENT_MESSAGES`] messages, with numbers, e-mail addresses and
//! passwords taken out first ([`redact`]). Neither the conversation nor the
//! answer is ever logged.

use std::time::Duration;

/// How many of the chat's latest messages the assistant reads.
pub const RECENT_MESSAGES: usize = 12;

/// How long an answer may take: the proxy may try several models in turn.
const TIMEOUT: Duration = Duration::from_secs(90);

/// The model asked for when none is set: the company proxy's fast one.
pub const DEFAULT_MODEL: &str = "gemini-flash";

/// The most of the knowledge base that is sent, in characters, so a large
/// file does not overrun a small model's context.
const KNOWLEDGE_LIMIT: usize = 60_000;

/// One message of the conversation, as the assistant reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Ours (the company's), rather than the customer's.
    pub from_me: bool,
    pub text: String,
}

/// Everything one suggestion needs, handed to the worker.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// The proxy's address, such as `http://172.16.0.3:4000`.
    pub url: String,
    pub model: String,
    /// The name the assistant answers as.
    pub name: String,
    /// The knowledge base file, read on the worker.
    pub knowledge: Option<std::path::PathBuf>,
    /// The conversation, oldest first, already redacted.
    pub turns: Vec<Turn>,
}

// The conversation is private: a debug print names only its size.
impl std::fmt::Debug for Request {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Request")
            .field("model", &self.model)
            .field("turns", &self.turns.len())
            .finish_non_exhaustive()
    }
}

/// An API key on its way to the OS keyring. It is a secret: a debug print
/// never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(pub String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApiKey(..)")
    }
}

/// What replaces a number that could identify someone or pay for something.
const NUMBER_REMOVED: &str = "[número removido]";
/// What replaces an e-mail address.
const EMAIL_REMOVED: &str = "[e-mail removido]";
/// What replaces a password, PIN or token.
const SECRET_REMOVED: &str = "[senha removida]";

/// Words after which the next word is a secret.
const SECRET_WORDS: &[&str] = &[
    "senha", "password", "pass", "pin", "token", "codigo", "código", "code",
];

/// `text` with what must not leave the company taken out: e-mail addresses,
/// any run of eight or more digits (CPF, CNPJ, phone, card and account
/// numbers; dates are kept), and the word after "senha", "PIN", "token" and
/// the like. Short numbers such as an extension or an order step stay.
pub fn redact(text: &str) -> String {
    let words = redact_secrets(text);
    let emails = redact_emails(&words);
    redact_numbers(&emails)
}

fn redact_emails(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, token) in text.split(' ').enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let bare = token.trim_matches(|ch: char| !ch.is_alphanumeric());
        let is_email = bare.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && domain.contains('.') && !domain.starts_with('.')
        });
        if is_email {
            // Keep the punctuation around it.
            let start = token.find(bare).unwrap_or(0);
            out.push_str(&token[..start]);
            out.push_str(EMAIL_REMOVED);
            out.push_str(&token[start + bare.len()..]);
        } else {
            out.push_str(token);
        }
    }
    out
}

fn redact_secrets(text: &str) -> String {
    let bare =
        |token: &str| crate::util::search_key(token.trim_matches(|ch: char| !ch.is_alphanumeric()));
    let mut out = String::with_capacity(text.len());
    let mut hide_next = false;
    for (index, token) in text.split(' ').enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let word = bare(token);
        // Little words between "senha" and the secret: "senha é 1234".
        let filler = matches!(
            word.as_str(),
            "e" | "eh" | "is" | "de" | "do" | "da" | "the"
        );
        if hide_next && !word.is_empty() && !filler {
            out.push_str(SECRET_REMOVED);
            // Punctuation after the secret stays.
            if let Some(last) = token
                .chars()
                .last()
                .filter(|ch| matches!(ch, '.' | ',' | ';' | '!' | '?'))
            {
                out.push(last);
            }
            hide_next = false;
            continue;
        }
        // "senha:1234" names its secret in the same word.
        let (head, glued) = match token.split_once([':', '=']) {
            Some((head, after)) => (head, Some(after).filter(|after| !after.is_empty())),
            None => (token, None),
        };
        let secret_word = SECRET_WORDS
            .iter()
            .any(|secret| crate::util::search_key(secret) == bare(head));
        if secret_word {
            match glued {
                Some(after) => {
                    out.push_str(&token[..token.len() - after.len()]);
                    out.push_str(SECRET_REMOVED);
                }
                None => {
                    out.push_str(token);
                    hide_next = true;
                }
            }
            continue;
        }
        out.push_str(token);
        if !word.is_empty() && !filler {
            hide_next = false;
        }
    }
    out
}

/// Characters a number is written with between its digits.
fn separator(ch: char) -> bool {
    matches!(ch, ' ' | '.' | '-' | '/' | '(' | ')')
}

fn redact_numbers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_digit() {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        // A run of digits joined by up to three separators at a time, as in
        // "(54) 99999-1234".
        let start = index;
        let mut end = index + 1;
        let mut cursor = end;
        loop {
            let mut next = cursor;
            while next < chars.len() && next - cursor < 3 && separator(chars[next]) {
                next += 1;
            }
            if next < chars.len() && chars[next].is_ascii_digit() {
                while next < chars.len() && chars[next].is_ascii_digit() {
                    next += 1;
                }
                end = next;
                cursor = next;
            } else {
                break;
            }
        }
        let run: String = chars[start..end].iter().collect();
        let digits = |text: &str| text.chars().filter(char::is_ascii_digit).count();
        if run.split(' ').any(is_date) {
            // A date keeps the run to its words: "07/12/2026 13" is a date and an hour.
            let words: Vec<&str> = run
                .split(' ')
                .map(|word| {
                    if digits(word) >= 8 && !is_date(word) {
                        NUMBER_REMOVED
                    } else {
                        word
                    }
                })
                .collect();
            out.push_str(&words.join(" "));
        } else if digits(&run) >= 8 {
            // A "+55" or "(" before the run belongs to the number.
            while out.ends_with(['+', '(']) {
                out.pop();
            }
            out.push_str(NUMBER_REMOVED);
        } else {
            out.push_str(&run);
        }
        index = end;
    }
    out
}

/// Whether a run of digits is a date, such as 07/12/2026 or 7/12.
fn is_date(run: &str) -> bool {
    let parts: Vec<&str> = run.split('/').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|part| part.chars().all(|ch| ch.is_ascii_digit()))
        && parts[0].len() <= 2
        && parts[1].len() <= 2
        && parts.get(2).is_none_or(|year| matches!(year.len(), 2 | 4))
}

/// The conversation's text as the assistant reads it: the last
/// [`RECENT_MESSAGES`] messages that say something, redacted, without the
/// attendant's `*Name:*` line on ours.
pub fn turns(messages: &[crate::model::Message]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = messages
        .iter()
        .rev()
        .filter(|message| !message.id.starts_with(crate::model::CALL_ENTRY_PREFIX))
        .filter_map(|message| {
            let text = message.content.full_summary();
            let text = unsigned(&text);
            (!text.trim().is_empty()).then(|| Turn {
                from_me: message.from_me,
                text: redact(text.trim()),
            })
        })
        .take(RECENT_MESSAGES)
        .collect();
    turns.reverse();
    turns
}

/// A message without the attendant signature's first line (`*Name:*`).
fn unsigned(text: &str) -> &str {
    match text.split_once('\n') {
        Some((first, rest)) if first.starts_with('*') && first.ends_with(":*") => rest,
        _ => text,
    }
}

/// The instructions the assistant answers by.
fn instructions(name: &str, knowledge: &str) -> String {
    let name = if name.trim().is_empty() {
        "o assistente virtual"
    } else {
        name.trim()
    };
    format!(
        "Você é {name}, assistente de atendimento por WhatsApp. Escreva a próxima resposta da \
empresa para o cliente, com base na conversa e apenas na base de conhecimento abaixo.\n\
Regras:\n\
- Oriente como abrir um chamado ou como resolver problemas simples, passo a passo.\n\
- Nunca peça nem aceite dados sensíveis (CPF, senhas, cartões, dados bancários, documentos). \
Se o cliente enviar algum, diga que não pode recebê-los por aqui.\n\
- Trechos como [número removido] foram retirados de propósito: não peça que sejam reenviados.\n\
- Se a resposta não estiver na base de conhecimento, diga que um atendente vai verificar, sem inventar.\n\
- Responda em português, curto e cordial, como numa conversa de WhatsApp, sem assinatura e sem \
o seu nome no início.\n\n\
Base de conhecimento:\n{knowledge}"
    )
}

/// The chat completion request for `request`, with the knowledge base read.
pub fn body(request: &Request, knowledge: &str) -> serde_json::Value {
    let mut messages = vec![serde_json::json!({
        "role": "system",
        "content": instructions(&request.name, knowledge),
    })];
    messages.extend(request.turns.iter().map(|turn| {
        serde_json::json!({
            "role": if turn.from_me { "assistant" } else { "user" },
            "content": turn.text,
        })
    }));
    let model = if request.model.trim().is_empty() {
        DEFAULT_MODEL
    } else {
        request.model.trim()
    };
    serde_json::json!({
        "model": model,
        "messages": messages,
        "temperature": 0.3,
    })
}

/// The chat completions address for the server at `url`, whether it was
/// written bare (a LiteLLM proxy's `host:port`), with its API's base path
/// (`/v1`, or Google AI Studio's `/v1beta/openai`), or in full.
pub fn endpoint(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    if url.ends_with("/chat/completions") {
        return url.to_owned();
    }
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    if after_scheme.contains('/') {
        format!("{url}/chat/completions")
    } else {
        format!("{url}/v1/chat/completions")
    }
}

/// The longest reason from a refusal that is shown, in characters.
const REFUSAL_LIMIT: usize = 300;

/// Why the server refused, from its error body: OpenAI's and LiteLLM's
/// `{"error": {"message": ..}}`, or Google's, which comes in a list. Only the
/// server's own words, cut short; never the conversation.
pub fn refusal(body: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    let json = json.get(0).unwrap_or(&json);
    let error = &json["error"];
    let message = error["message"].as_str().or_else(|| error.as_str())?.trim();
    let message = message.lines().next().unwrap_or_default();
    (!message.is_empty()).then(|| message.chars().take(REFUSAL_LIMIT).collect())
}

/// The suggestion's text from a chat completion answer.
pub fn answer(json: &serde_json::Value) -> Option<String> {
    let text = json["choices"][0]["message"]["content"].as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Asks the proxy for a suggestion. Blocking: run it off the interface.
/// An error is worded for the reader and never holds the conversation.
/// `key`, when there is one, goes as a bearer token, as OpenAI-compatible
/// services such as Google AI Studio expect.
pub fn suggest(
    locale: crate::i18n::Locale,
    request: &Request,
    key: Option<&str>,
) -> Result<String, String> {
    if request.url.trim().is_empty() {
        return Err(
            crate::i18n::gettext(locale, "Set the assistant's address in Settings first.")
                .into_owned(),
        );
    }
    let knowledge = match &request.knowledge {
        Some(path) => std::fs::read_to_string(path).map_err(|error| {
            crate::i18n::gettext(locale, "Could not read the knowledge base: {error}")
                .replace("{error}", &error.to_string())
        })?,
        None => String::new(),
    };
    let knowledge: String = knowledge.chars().take(KNOWLEDGE_LIMIT).collect();
    let body = body(request, &knowledge).to_string();
    // The proxy may be on the company's network: no proxy between.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        // A refusal's body says why (a wrong model, a bad key): read it.
        .http_status_as_error(false)
        .build()
        .into();
    let failed = |error: String| {
        crate::i18n::gettext(locale, "The assistant did not answer: {error}")
            .replace("{error}", &error)
    };
    let mut post = agent
        .post(&endpoint(&request.url))
        .header("Content-Type", "application/json");
    if let Some(key) = key.map(str::trim).filter(|key| !key.is_empty()) {
        post = post.header("Authorization", &format!("Bearer {key}"));
    }
    let mut response = post.send(body).map_err(|error| failed(error.to_string()))?;
    let status = response.status();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|error| failed(error.to_string()))?;
    if !status.is_success() {
        let reason = refusal(&text).map_or_else(
            || format!("HTTP {}", status.as_u16()),
            |reason| format!("HTTP {}: {reason}", status.as_u16()),
        );
        return Err(failed(reason));
    }
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| failed(error.to_string()))?;
    answer(&json).ok_or_else(|| failed(crate::i18n::gettext(locale, "empty answer").into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_and_cards_are_taken_out() {
        assert_eq!(
            redact("meu cpf é 123.456.789-09 ok"),
            "meu cpf é [número removido] ok"
        );
        assert_eq!(redact("CNPJ 12.345.678/0001-90"), "CNPJ [número removido]");
        assert_eq!(
            redact("cartão 4111 1111 1111 1111"),
            "cartão [número removido]"
        );
        assert_eq!(
            redact("me liga no +55 (54) 99999-1234"),
            "me liga no [número removido]"
        );
    }

    #[test]
    fn short_numbers_and_dates_stay() {
        assert_eq!(redact("ramal 4410"), "ramal 4410");
        assert_eq!(
            redact("pedido 1234 de 07/12/2026"),
            "pedido 1234 de 07/12/2026"
        );
        assert_eq!(redact("passo 2 e 3"), "passo 2 e 3");
        assert_eq!(redact("dia 07/12/2026 13:00"), "dia 07/12/2026 13:00");
    }

    #[test]
    fn emails_are_taken_out() {
        assert_eq!(
            redact("escreve para (ana@empresa.com.br)."),
            "escreve para ([e-mail removido])."
        );
        assert_eq!(redact("@todos bom dia"), "@todos bom dia");
    }

    #[test]
    fn secrets_after_their_word_are_taken_out() {
        assert_eq!(
            redact("minha senha é abc123"),
            "minha senha é [senha removida]"
        );
        assert_eq!(redact("senha: Xy!9"), "senha: [senha removida]");
        assert_eq!(
            redact("Senha:Xy!9 obrigado"),
            "Senha:[senha removida] obrigado"
        );
        assert_eq!(redact("o PIN 4321."), "o PIN [senha removida].");
        assert_eq!(redact("esqueci a senha"), "esqueci a senha");
    }

    #[test]
    fn the_signature_line_is_not_read() {
        assert_eq!(unsigned("*Carlos:*\nOlá!"), "Olá!");
        assert_eq!(unsigned("*importante* olá"), "*importante* olá");
    }

    #[test]
    fn a_refusal_says_the_servers_reason() {
        let google = r#"[{"error": {"code": 404, "message": "models/gemini-flash is not found for API version v1main", "status": "NOT_FOUND"}}]"#;
        assert_eq!(
            refusal(google).as_deref(),
            Some("models/gemini-flash is not found for API version v1main")
        );
        let openai = r#"{"error": {"message": "Invalid API key", "type": "auth"}}"#;
        assert_eq!(refusal(openai).as_deref(), Some("Invalid API key"));
        assert_eq!(refusal("<html>not found</html>"), None);
    }

    #[test]
    fn an_api_key_never_shows_in_a_debug_print() {
        assert_eq!(format!("{:?}", ApiKey("AIzaSecret".into())), "ApiKey(..)");
    }

    #[test]
    fn the_endpoint_is_found_however_written() {
        let full = "http://172.16.0.3:4000/v1/chat/completions";
        assert_eq!(endpoint("http://172.16.0.3:4000"), full);
        assert_eq!(endpoint("http://172.16.0.3:4000/"), full);
        assert_eq!(endpoint("http://172.16.0.3:4000/v1"), full);
        assert_eq!(endpoint(full), full);
        let studio = "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
        assert_eq!(
            endpoint("https://generativelanguage.googleapis.com/v1beta/openai/"),
            studio
        );
        assert_eq!(endpoint(studio), studio);
    }

    #[test]
    fn the_request_carries_the_rules_the_knowledge_and_the_turns() {
        let request = Request {
            url: "http://proxy".into(),
            model: String::new(),
            name: "Gotinha".into(),
            knowledge: None,
            turns: vec![
                Turn {
                    from_me: false,
                    text: "não consigo entrar".into(),
                },
                Turn {
                    from_me: true,
                    text: "qual sistema?".into(),
                },
            ],
        };
        let body = body(&request, "Abra chamados no TomTicket.");
        assert_eq!(body["model"], DEFAULT_MODEL);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("Gotinha"));
        assert!(system.contains("Abra chamados no TomTicket."));
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["role"], "assistant");
        // A debug print never shows the conversation.
        assert!(!format!("{request:?}").contains("consigo"));
    }

    #[test]
    fn an_answer_is_read_from_the_first_choice() {
        let json = serde_json::json!({"choices": [{"message": {"content": "  Olá!  "}}]});
        assert_eq!(answer(&json).as_deref(), Some("Olá!"));
        assert_eq!(answer(&serde_json::json!({"choices": []})), None);
    }
}
