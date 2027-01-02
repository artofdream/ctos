//! Chat templates and end-of-generation metadata (Step 7b, `no_std` + `alloc`).
//!
//! Reads the special-token IDs and the optional `tokenizer.chat_template` string
//! from GGUF metadata, detects a built-in chat format (ChatML or Llama 3) from
//! that metadata or from special tokens in the vocabulary, renders multi-turn
//! conversations into prompt text, and collects the token IDs that end a turn.
//!
//! The Jinja `tokenizer.chat_template` text is only inspected for detection and for a
//! default system prompt; it is not executed. The built-in renderers follow the common
//! ChatML layout used by SmolLM2-Instruct and Qwen models and the Llama 3 Instruct header layout.
//!
//! Step 7c: SmolLM2-Instruct templates insert a default system turn
//! (`<|im_start|>system\nYou are a helpful AI assistant named SmolLM, trained by Hugging Face<|im_end|>\n`)
//! when the conversation does not start with a `system` message. [`SpecialTokens::default_system_prompt`]
//! recognises that pattern, and [`apply_default_system_prompt`] inserts it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::gguf::GgufFile;
use crate::tokenizer::Tokenizer;

/// Vocabulary pieces that end a turn or a sequence when a model defines them.
pub const END_OF_TURN_PIECES: [&str; 5] = [
    "<|im_end|>",
    "<|eot_id|>",
    "<|endoftext|>",
    "<|end_of_text|>",
    "</s>",
];

/// Special-token metadata read from a GGUF file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpecialTokens {
    /// `tokenizer.ggml.bos_token_id`, if set.
    pub bos_token_id: Option<u32>,
    /// `tokenizer.ggml.eos_token_id`, if set.
    pub eos_token_id: Option<u32>,
    /// `tokenizer.ggml.eot_token_id`, if set (Llama 3 end-of-turn).
    pub eot_token_id: Option<u32>,
    /// `tokenizer.chat_template`, if present.
    pub chat_template: Option<String>,
    /// End-of-turn token IDs: `eos`, `eot`, then any of [`END_OF_TURN_PIECES`]
    /// found in the vocabulary, without duplicates.
    pub stop_token_ids: Vec<u32>,
    /// Default system message that the ChatML `tokenizer.chat_template` inserts when the
    /// conversation does not start with a `system` message (SmolLM2-Instruct), if any.
    pub default_system_prompt: Option<String>,
}

/// Extract the default system message from a ChatML template that inserts one when the
/// first message is not a system message.
///
/// Recognises the SmolLM2-Instruct pattern: a condition `messages[0]['role'] != 'system'`
/// guarding a literal `<|im_start|>system\n...<|im_end|>` turn. Returns `None` for
/// templates without that condition or without such a literal turn.
pub fn default_system_prompt_from_template(template: &str) -> Option<String> {
    let cond = template
        .find("messages[0]['role'] != 'system'")
        .or_else(|| template.find("messages[0][\"role\"] != \"system\""))?;
    let guard_end = template[cond..].find("{% endif %}").map(|i| cond + i)?;
    let guarded = &template[cond..guard_end];
    let start_marker = "<|im_start|>system";
    let start = guarded.find(start_marker)? + start_marker.len();
    let rest = &guarded[start..];
    let rest = rest
        .strip_prefix("\\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("<|im_end|>")?;
    let content = rest[..end].replace("\\n", "\n");
    Some(content)
}

/// Return `messages` with the template's default system message prepended when the
/// resolved template is ChatML, a default system message exists, and the conversation
/// does not start with a `system` message. Otherwise the messages are returned unchanged.
pub fn apply_default_system_prompt(
    template: ChatTemplate,
    special: &SpecialTokens,
    messages: &[ChatMessage],
) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    if template == ChatTemplate::ChatMl
        && let Some(default) = special.default_system_prompt.as_deref()
        && messages.first().map(|m| m.role != "system").unwrap_or(true)
    {
        out.push(ChatMessage::new("system", default));
    }
    out.extend(messages.iter().cloned());
    out
}

fn read_opt_id(
    gguf: &GgufFile<'_>,
    key: &str,
    vocab_len: usize,
) -> Result<Option<u32>, EngineError> {
    match gguf.get_metadata(key) {
        None => Ok(None),
        Some(value) => {
            let id = value.as_u32().ok_or_else(|| {
                EngineError::InvalidModel(format!("metadata '{key}' is not an unsigned integer"))
            })?;
            // GGUF files commonly encode an unset optional token ID as u32::MAX.
            if id == u32::MAX {
                return Ok(None);
            }
            if (id as usize) >= vocab_len {
                return Err(EngineError::InvalidModel(format!(
                    "metadata '{key}'={id} is out of range for vocab size {vocab_len}"
                )));
            }
            Ok(Some(id))
        }
    }
}

impl SpecialTokens {
    /// Read special-token IDs, the chat template, and end-of-turn IDs from GGUF metadata.
    pub fn from_gguf(gguf: &GgufFile<'_>, tokenizer: &Tokenizer) -> Result<Self, EngineError> {
        let vocab_len = tokenizer.vocab_size();
        let bos_token_id = read_opt_id(gguf, "tokenizer.ggml.bos_token_id", vocab_len)?;
        let eos_token_id = read_opt_id(gguf, "tokenizer.ggml.eos_token_id", vocab_len)?;
        let eot_token_id = read_opt_id(gguf, "tokenizer.ggml.eot_token_id", vocab_len)?;

        let chat_template = match gguf.get_metadata("tokenizer.chat_template") {
            None => None,
            Some(value) => {
                if let Some(s) = value.as_str() {
                    Some(String::from(s))
                } else if let Some(items) = value.as_array() {
                    // Some converters store named templates as an array; use the first string.
                    items.iter().find_map(|v| v.as_str()).map(String::from)
                } else {
                    return Err(EngineError::InvalidModel(String::from(
                        "metadata 'tokenizer.chat_template' is not a string",
                    )));
                }
            }
        };

        let mut stop_token_ids = Vec::new();
        for id in [eos_token_id, eot_token_id].into_iter().flatten() {
            if !stop_token_ids.contains(&id) {
                stop_token_ids.push(id);
            }
        }
        for piece in END_OF_TURN_PIECES {
            if let Some(id) = tokenizer.token_id(piece)
                && !stop_token_ids.contains(&id)
            {
                stop_token_ids.push(id);
            }
        }

        let default_system_prompt = chat_template
            .as_deref()
            .and_then(default_system_prompt_from_template);

        Ok(Self {
            bos_token_id,
            eos_token_id,
            eot_token_id,
            chat_template,
            stop_token_ids,
            default_system_prompt,
        })
    }
}

/// One conversation turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Role name such as `system`, `user`, or `assistant`.
    pub role: String,
    /// Message text.
    pub content: String,
}

impl ChatMessage {
    /// Build a message from a role and its content.
    pub fn new(role: &str, content: &str) -> Self {
        Self {
            role: String::from(role),
            content: String::from(content),
        }
    }
}

/// Built-in chat prompt formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatTemplate {
    /// Detect from `tokenizer.chat_template`, then from vocabulary special tokens.
    Auto,
    /// `<|im_start|>role\ncontent<|im_end|>\n` turns (SmolLM2-Instruct, Qwen).
    ChatMl,
    /// `<|start_header_id|>role<|end_header_id|>\n\ncontent<|eot_id|>` turns (Llama 3 Instruct).
    Llama3,
    /// `role: content\n` lines followed by `assistant:`.
    Plain,
}

impl ChatTemplate {
    /// Parse `auto`, `chatml`, `llama3`, or `plain` (ASCII case-insensitive).
    pub fn parse(name: &str) -> Result<Self, EngineError> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "auto" => Ok(Self::Auto),
            "chatml" => Ok(Self::ChatMl),
            "llama3" | "llama-3" => Ok(Self::Llama3),
            "plain" => Ok(Self::Plain),
            _ => Err(EngineError::InvalidArgument(format!(
                "unknown chat template '{name}' (expected auto, chatml, llama3, or plain)"
            ))),
        }
    }

    /// Lower-case format name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ChatMl => "chatml",
            Self::Llama3 => "llama3",
            Self::Plain => "plain",
        }
    }

    /// Resolve [`ChatTemplate::Auto`] to a concrete format; other values are returned unchanged.
    ///
    /// Detection order: markers in `tokenizer.chat_template` (`<|im_start|>` for ChatML,
    /// `<|start_header_id|>` for Llama 3), then vocabulary pieces (`<|im_start|>` with
    /// `<|im_end|>`, or `<|start_header_id|>` with `<|eot_id|>`), otherwise [`ChatTemplate::Plain`].
    pub fn resolve(self, special: &SpecialTokens, tokenizer: &Tokenizer) -> Self {
        if self != Self::Auto {
            return self;
        }
        if let Some(t) = special.chat_template.as_deref() {
            if t.contains("<|im_start|>") {
                return Self::ChatMl;
            }
            if t.contains("<|start_header_id|>") {
                return Self::Llama3;
            }
        }
        if tokenizer.token_id("<|im_start|>").is_some()
            && tokenizer.token_id("<|im_end|>").is_some()
        {
            return Self::ChatMl;
        }
        if tokenizer.token_id("<|start_header_id|>").is_some()
            && tokenizer.token_id("<|eot_id|>").is_some()
        {
            return Self::Llama3;
        }
        Self::Plain
    }
}

fn check_messages(messages: &[ChatMessage]) -> Result<(), EngineError> {
    for m in messages {
        if m.role.is_empty()
            || !m
                .role
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(EngineError::InvalidArgument(format!(
                "invalid chat role '{}' (expected ASCII letters, digits, or '_')",
                m.role
            )));
        }
    }
    Ok(())
}

/// Render conversation turns as prompt text, ending with the assistant generation prompt.
///
/// [`ChatTemplate::Auto`] is treated as [`ChatTemplate::Plain`]; resolve it first with
/// [`ChatTemplate::resolve`]. For Llama 3 the text starts with the literal
/// `<|begin_of_text|>`; use [`encode_chat_prompt`] to get token IDs with the correct BOS.
pub fn render_chat_prompt(
    template: ChatTemplate,
    messages: &[ChatMessage],
) -> Result<String, EngineError> {
    check_messages(messages)?;
    let mut out = String::new();
    match template {
        ChatTemplate::ChatMl => {
            for m in messages {
                out.push_str("<|im_start|>");
                out.push_str(&m.role);
                out.push('\n');
                out.push_str(&m.content);
                out.push_str("<|im_end|>\n");
            }
            out.push_str("<|im_start|>assistant\n");
        }
        ChatTemplate::Llama3 => {
            out.push_str("<|begin_of_text|>");
            for m in messages {
                out.push_str("<|start_header_id|>");
                out.push_str(&m.role);
                out.push_str("<|end_header_id|>\n\n");
                out.push_str(m.content.trim());
                out.push_str("<|eot_id|>");
            }
            out.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
        }
        ChatTemplate::Auto | ChatTemplate::Plain => {
            for m in messages {
                out.push_str(&m.role);
                out.push_str(": ");
                out.push_str(&m.content);
                out.push('\n');
            }
            out.push_str("assistant:");
        }
    }
    Ok(out)
}

fn require_piece(
    tokenizer: &Tokenizer,
    piece: &str,
    template: ChatTemplate,
) -> Result<u32, EngineError> {
    tokenizer.token_id(piece).ok_or_else(|| {
        EngineError::InvalidArgument(format!(
            "chat template '{}' needs vocabulary token '{piece}', which this model does not define",
            template.name()
        ))
    })
}

/// Render and tokenize a chat prompt.
///
/// Special tokens are inserted by ID, so the result does not depend on whether the
/// tokenizer marks them as control tokens. Message text is encoded without adding BOS.
///
/// - ChatML: BOS is prepended only if `tokenizer.ggml.add_bos_token` is true.
/// - Llama 3: starts with `bos_token_id` (the `<|begin_of_text|>` token).
/// - Plain: BOS follows the tokenizer default, as for a raw `generate --prompt`.
pub fn encode_chat_prompt(
    tokenizer: &Tokenizer,
    template: ChatTemplate,
    messages: &[ChatMessage],
) -> Result<Vec<u32>, EngineError> {
    check_messages(messages)?;
    let mut out = Vec::new();
    match template {
        ChatTemplate::ChatMl => {
            if tokenizer.default_add_bos()
                && let Some(bos) = tokenizer.bos_token_id
            {
                out.push(bos);
            }
            let im_start = require_piece(tokenizer, "<|im_start|>", ChatTemplate::ChatMl)?;
            let im_end = require_piece(tokenizer, "<|im_end|>", ChatTemplate::ChatMl)?;
            for m in messages {
                out.push(im_start);
                out.extend(tokenizer.encode(&format!("{}\n{}", m.role, m.content), false)?);
                out.push(im_end);
                out.extend(tokenizer.encode("\n", false)?);
            }
            out.push(im_start);
            out.extend(tokenizer.encode("assistant\n", false)?);
        }
        ChatTemplate::Llama3 => {
            let bos = tokenizer
                .token_id("<|begin_of_text|>")
                .or(tokenizer.bos_token_id)
                .ok_or_else(|| {
                    EngineError::InvalidArgument(String::from(
                        "chat template 'llama3' needs a BOS token ('<|begin_of_text|>' or bos_token_id)",
                    ))
                })?;
            let start = require_piece(tokenizer, "<|start_header_id|>", ChatTemplate::Llama3)?;
            let end = require_piece(tokenizer, "<|end_header_id|>", ChatTemplate::Llama3)?;
            let eot = require_piece(tokenizer, "<|eot_id|>", ChatTemplate::Llama3)?;
            out.push(bos);
            for m in messages {
                out.push(start);
                out.extend(tokenizer.encode(&m.role, false)?);
                out.push(end);
                out.extend(tokenizer.encode(&format!("\n\n{}", m.content.trim()), false)?);
                out.push(eot);
            }
            out.push(start);
            out.extend(tokenizer.encode("assistant", false)?);
            out.push(end);
            out.extend(tokenizer.encode("\n\n", false)?);
        }
        ChatTemplate::Auto | ChatTemplate::Plain => {
            let text = render_chat_prompt(ChatTemplate::Plain, messages)?;
            out.extend(tokenizer.encode_default(&text)?);
        }
    }
    Ok(out)
}

/// How an assistant reply ended, which decides how its turn is closed in the KV cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantTurnEnd {
    /// The model sampled this end-of-turn / end-of-sequence token (not yet in the cache).
    StopToken(u32),
    /// Generation stopped without an end-of-turn token (`--max-new-tokens`, a stop
    /// string, or a full context).
    Length,
}

/// Tokens that close an assistant turn so the KV cache ends exactly where the chat
/// template ends that turn in a freshly rendered multi-turn prompt.
///
/// Single-turn generation stops *before* feeding a sampled stop token, and the last
/// emitted token of a length-limited reply is not fed either. A following turn must
/// therefore first write the reply's last token (done by the caller) and then these
/// closing tokens:
///
/// - ChatML: `<|im_end|>` followed by `\n`, matching `content<|im_end|>\n`.
/// - Llama 3: `<|eot_id|>`, matching `content<|eot_id|>`.
/// - Plain: `\n`, matching `assistant: content\n`.
///
/// When the reply ended on the template's own end-of-turn token, that token is reused.
/// When it ended on a different stop token (for example `<|endoftext|>`), the
/// template's end-of-turn token is written instead, so the cache still matches the
/// rendered transcript. Special tokens are inserted by ID, as in [`encode_chat_prompt`].
pub fn assistant_turn_closing_tokens(
    tokenizer: &Tokenizer,
    template: ChatTemplate,
    end: AssistantTurnEnd,
) -> Result<Vec<u32>, EngineError> {
    let mut out = Vec::new();
    match template {
        ChatTemplate::ChatMl => {
            let im_end = require_piece(tokenizer, "<|im_end|>", ChatTemplate::ChatMl)?;
            match end {
                AssistantTurnEnd::StopToken(id) if id == im_end => out.push(id),
                _ => out.push(im_end),
            }
            out.extend(tokenizer.encode("\n", false)?);
        }
        ChatTemplate::Llama3 => {
            let eot = require_piece(tokenizer, "<|eot_id|>", ChatTemplate::Llama3)?;
            match end {
                AssistantTurnEnd::StopToken(id) if id == eot => out.push(id),
                _ => out.push(eot),
            }
        }
        ChatTemplate::Auto | ChatTemplate::Plain => {
            out.extend(tokenizer.encode("\n", false)?);
        }
    }
    Ok(out)
}

/// Encode the tokens appended for the next user turn after a closed assistant turn,
/// ending with the assistant generation prompt.
///
/// The result is the suffix that [`encode_chat_prompt`] adds for this user message
/// when it renders the whole conversation, so appending it to a cache that ends at
/// the previous turn boundary reproduces the full-history prompt token for token.
/// No BOS is added, because BOS only ever appears at the start of the conversation.
/// For Llama 3 the user content is trimmed, as in [`render_chat_prompt`].
pub fn encode_chat_user_turn(
    tokenizer: &Tokenizer,
    template: ChatTemplate,
    user_text: &str,
) -> Result<Vec<u32>, EngineError> {
    let mut out = Vec::new();
    match template {
        ChatTemplate::ChatMl => {
            let im_start = require_piece(tokenizer, "<|im_start|>", ChatTemplate::ChatMl)?;
            let im_end = require_piece(tokenizer, "<|im_end|>", ChatTemplate::ChatMl)?;
            out.push(im_start);
            out.extend(tokenizer.encode(&format!("user\n{user_text}"), false)?);
            out.push(im_end);
            out.extend(tokenizer.encode("\n", false)?);
            out.push(im_start);
            out.extend(tokenizer.encode("assistant\n", false)?);
        }
        ChatTemplate::Llama3 => {
            let start = require_piece(tokenizer, "<|start_header_id|>", ChatTemplate::Llama3)?;
            let end = require_piece(tokenizer, "<|end_header_id|>", ChatTemplate::Llama3)?;
            let eot = require_piece(tokenizer, "<|eot_id|>", ChatTemplate::Llama3)?;
            out.push(start);
            out.extend(tokenizer.encode("user", false)?);
            out.push(end);
            out.extend(tokenizer.encode(&format!("\n\n{}", user_text.trim()), false)?);
            out.push(eot);
            out.push(start);
            out.extend(tokenizer.encode("assistant", false)?);
            out.push(end);
            out.extend(tokenizer.encode("\n\n", false)?);
        }
        ChatTemplate::Auto | ChatTemplate::Plain => {
            out.extend(tokenizer.encode(&format!("user: {user_text}\nassistant:"), false)?);
        }
    }
    Ok(out)
}

/// Why generation stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The `--max-new-tokens` budget (or the context length) was reached.
    MaxTokens,
    /// An end-of-sequence or end-of-turn token was sampled.
    EosToken,
    /// A `--stop` text sequence appeared in the generated text.
    StopSequence,
}

impl StopReason {
    /// Stable lower-case name printed by `engine-host`.
    pub fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::EosToken => "eos_token",
            Self::StopSequence => "stop_sequence",
        }
    }
}

/// Find the earliest occurrence of any non-empty stop string in `text`.
///
/// Returns the byte offset where the generated text should be cut.
pub fn find_stop_sequence(text: &str, stops: &[String]) -> Option<usize> {
    stops
        .iter()
        .filter(|s| !s.is_empty())
        .filter_map(|s| text.find(s.as_str()))
        .min()
}

/// Length of the longest suffix of `text` that is a proper prefix of some stop string.
///
/// Streaming printers hold this many trailing bytes back so that a stop string split
/// across tokens is never printed before it can be matched.
pub fn partial_stop_suffix_len(text: &str, stops: &[String]) -> usize {
    let mut best = 0usize;
    for s in stops.iter().filter(|s| !s.is_empty()) {
        let max = s.len().min(text.len());
        for k in (best + 1..=max).rev() {
            let tail = &text[text.len() - k..];
            if s.starts_with(tail) && k < s.len() {
                best = k;
                break;
            }
        }
    }
    best
}

/// How to display `<think>...</think>` reasoning blocks (e.g. Qwen3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThinkMode {
    /// Emit raw output including any `<think>...</think>` blocks (default).
    #[default]
    Show,
    /// Hide `<think>...</think>` blocks (and immediately following blank lines).
    Hide,
}

impl ThinkMode {
    /// Parse `"show"` or `"hide"` (ASCII case-insensitive).
    pub fn parse(name: &str) -> Result<Self, EngineError> {
        if name.eq_ignore_ascii_case("show") {
            Ok(Self::Show)
        } else if name.eq_ignore_ascii_case("hide") {
            Ok(Self::Hide)
        } else {
            Err(EngineError::InvalidArgument(format!(
                "unknown --think mode '{name}' (expected 'show' or 'hide')"
            )))
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Hide => "hide",
        }
    }
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// Streaming filter for `<think>...</think>` reasoning blocks.
#[derive(Debug, Clone)]
pub struct ThinkFilter {
    mode: ThinkMode,
    in_think: bool,
    trim_leading_newlines: bool,
    pending: String,
}

impl ThinkFilter {
    pub fn new(mode: ThinkMode) -> Self {
        Self {
            mode,
            in_think: false,
            trim_leading_newlines: false,
            pending: String::new(),
        }
    }

    /// Push a newly decoded UTF-8 chunk and return the portion safe to display now.
    pub fn push(&mut self, chunk: &str) -> String {
        if self.mode == ThinkMode::Show {
            return String::from(chunk);
        }
        self.pending.push_str(chunk);
        let mut out = String::new();
        loop {
            if self.in_think {
                if let Some(idx) = self.pending.find(THINK_CLOSE) {
                    self.pending.drain(..idx + THINK_CLOSE.len());
                    self.in_think = false;
                    self.trim_leading_newlines = true;
                } else {
                    let keep = partial_tag_suffix_len(&self.pending, THINK_CLOSE);
                    let drop_len = self.pending.len() - keep;
                    if drop_len > 0 {
                        self.pending.drain(..drop_len);
                    }
                    break;
                }
            } else {
                if self.trim_leading_newlines {
                    let trimmed = self.pending.trim_start_matches(['\n', '\r']);
                    let dropped = self.pending.len() - trimmed.len();
                    if dropped > 0 {
                        self.pending.drain(..dropped);
                    }
                    if self.pending.is_empty() {
                        break;
                    }
                    self.trim_leading_newlines = false;
                }
                if let Some(idx) = self.pending.find(THINK_OPEN) {
                    out.push_str(&self.pending[..idx]);
                    self.pending.drain(..idx + THINK_OPEN.len());
                    self.in_think = true;
                } else {
                    let keep = partial_tag_suffix_len(&self.pending, THINK_OPEN);
                    let emit = self.pending.len() - keep;
                    if emit > 0 {
                        out.push_str(&self.pending[..emit]);
                        self.pending.drain(..emit);
                    }
                    break;
                }
            }
        }
        out
    }

    /// Flush any remaining buffered text at end of generation.
    pub fn finish(&mut self) -> String {
        if self.mode == ThinkMode::Show || self.in_think {
            self.pending.clear();
            return String::new();
        }
        if self.trim_leading_newlines {
            let trimmed = self.pending.trim_start_matches(['\n', '\r']);
            let dropped = self.pending.len() - trimmed.len();
            if dropped > 0 {
                self.pending.drain(..dropped);
            }
            self.trim_leading_newlines = false;
        }
        core::mem::take(&mut self.pending)
    }
}

fn partial_tag_suffix_len(s: &str, tag: &str) -> usize {
    let max_len = (tag.len() - 1).min(s.len());
    for len in (1..=max_len).rev() {
        if s.is_char_boundary(s.len() - len) && s.ends_with(&tag[..len]) {
            return len;
        }
    }
    0
}

/// Remove all `<think>...</think>` blocks (and any unclosed trailing `<think>` block)
/// from `text`.
pub fn strip_think_blocks(text: &str) -> String {
    let mut filter = ThinkFilter::new(ThinkMode::Hide);
    let mut out = filter.push(text);
    out.push_str(&filter.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::GGUF_MAGIC;
    use alloc::vec;

    fn push_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    enum Kv<'a> {
        U32(&'a str, u32),
        Bool(&'a str, bool),
        Str(&'a str, &'a str),
    }

    /// Tokenizer-only GGUF: `tokens` plus extra metadata.
    fn build(tokens: &[&str], types: Option<&[i32]>, model: &str, extra: &[Kv<'_>]) -> Vec<u8> {
        let mut kv_count = 2 + u64::from(types.is_some()) + extra.len() as u64;
        let _ = &mut kv_count;
        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&kv_count.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.model");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, model);

        push_str(&mut buf, "tokenizer.ggml.tokens");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&(tokens.len() as u64).to_le_bytes());
        for t in tokens {
            push_str(&mut buf, t);
        }
        if let Some(tt) = types {
            push_str(&mut buf, "tokenizer.ggml.token_type");
            buf.extend_from_slice(&9u32.to_le_bytes());
            buf.extend_from_slice(&5u32.to_le_bytes());
            buf.extend_from_slice(&(tt.len() as u64).to_le_bytes());
            for t in tt {
                buf.extend_from_slice(&t.to_le_bytes());
            }
        }
        for kv in extra {
            match kv {
                Kv::U32(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&4u32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                Kv::Bool(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&7u32.to_le_bytes());
                    buf.push(u8::from(*v));
                }
                Kv::Str(k, v) => {
                    push_str(&mut buf, k);
                    buf.extend_from_slice(&8u32.to_le_bytes());
                    push_str(&mut buf, v);
                }
            }
        }
        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        buf
    }

    fn load(bytes: &[u8]) -> (Tokenizer, SpecialTokens) {
        let gguf = GgufFile::from_bytes(bytes).unwrap();
        let tok = Tokenizer::from_gguf(&gguf).unwrap();
        let special = SpecialTokens::from_gguf(&gguf, &tok).unwrap();
        (tok, special)
    }

    /// GPT-2 byte-level vocab: specials first, then all 256 byte characters.
    fn gpt2_vocab(specials: &[&str]) -> (Vec<String>, Vec<i32>) {
        let mut tokens: Vec<String> = specials.iter().map(|s| String::from(*s)).collect();
        let mut types = vec![3i32; specials.len()];
        let mut buf = [0u8; 4];
        for b in 0u8..=255 {
            tokens.push(String::from(
                crate::tokenizer::byte_to_gpt2_char(b).encode_utf8(&mut buf),
            ));
            types.push(1);
        }
        (tokens, types)
    }

    const CHATML_TEMPLATE: &str = "{% for message in messages %}{{'<|im_start|>' + message['role'] + '\n' + message['content'] + '<|im_end|>' + '\n'}}{% endfor %}{% if add_generation_prompt %}{{ '<|im_start|>assistant\n' }}{% endif %}";
    const LLAMA3_TEMPLATE: &str = "{{- bos_token }}{% for message in messages %}{{ '<|start_header_id|>' + message['role'] + '<|end_header_id|>\n\n' + message['content'] | trim + '<|eot_id|>' }}{% endfor %}";

    fn chatml_fixture(template: Option<&str>) -> Vec<u8> {
        let (tokens, types) = gpt2_vocab(&["<|endoftext|>", "<|im_start|>", "<|im_end|>"]);
        let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let mut extra = vec![
            Kv::U32("tokenizer.ggml.bos_token_id", 0),
            Kv::U32("tokenizer.ggml.eos_token_id", 2),
            Kv::Bool("tokenizer.ggml.add_bos_token", false),
        ];
        if let Some(t) = template {
            extra.push(Kv::Str("tokenizer.chat_template", t));
        }
        build(&refs, Some(&types), "gpt2", &extra)
    }

    fn llama3_fixture(template: Option<&str>) -> Vec<u8> {
        let (tokens, types) = gpt2_vocab(&[
            "<|begin_of_text|>",
            "<|end_of_text|>",
            "<|start_header_id|>",
            "<|end_header_id|>",
            "<|eot_id|>",
        ]);
        let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let mut extra = vec![
            Kv::U32("tokenizer.ggml.bos_token_id", 0),
            Kv::U32("tokenizer.ggml.eos_token_id", 1),
            Kv::U32("tokenizer.ggml.eot_token_id", 4),
        ];
        if let Some(t) = template {
            extra.push(Kv::Str("tokenizer.chat_template", t));
        }
        build(&refs, Some(&types), "gpt2", &extra)
    }

    #[test]
    fn reads_special_token_metadata_and_collects_end_of_turn_ids() {
        let (_, s) = load(&llama3_fixture(Some(LLAMA3_TEMPLATE)));
        assert_eq!(s.bos_token_id, Some(0));
        assert_eq!(s.eos_token_id, Some(1));
        assert_eq!(s.eot_token_id, Some(4));
        assert_eq!(s.chat_template.as_deref(), Some(LLAMA3_TEMPLATE));
        // eos, eot, then <|end_of_text|> already covered by eos (id 1).
        assert_eq!(s.stop_token_ids, vec![1, 4]);

        let (_, c) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        assert_eq!(c.eot_token_id, None);
        assert_eq!(c.stop_token_ids, vec![2, 0]); // <|im_end|> eos, then <|endoftext|>
    }

    #[test]
    fn sentencepiece_eos_piece_and_unset_sentinel() {
        let tokens = ["<unk>", "<s>", "</s>", "a"];
        let bytes = build(
            &tokens,
            None,
            "llama",
            &[
                Kv::U32("tokenizer.ggml.bos_token_id", 1),
                Kv::U32("tokenizer.ggml.eos_token_id", 2),
                Kv::U32("tokenizer.ggml.eot_token_id", u32::MAX),
            ],
        );
        let (_, s) = load(&bytes);
        assert_eq!(s.eot_token_id, None);
        assert_eq!(s.chat_template, None);
        assert_eq!(s.stop_token_ids, vec![2]);
    }

    #[test]
    fn rejects_out_of_range_or_mistyped_special_token_metadata() {
        let tokens = ["<unk>", "<s>", "</s>"];
        let bad = build(
            &tokens,
            None,
            "llama",
            &[Kv::U32("tokenizer.ggml.eot_token_id", 9)],
        );
        let gguf = GgufFile::from_bytes(&bad).unwrap();
        let tok = Tokenizer::from_gguf(&gguf).unwrap();
        assert!(SpecialTokens::from_gguf(&gguf, &tok).is_err());

        let mistyped = build(
            &tokens,
            None,
            "llama",
            &[Kv::Str("tokenizer.ggml.eot_token_id", "x")],
        );
        let gguf = GgufFile::from_bytes(&mistyped).unwrap();
        assert!(SpecialTokens::from_gguf(&gguf, &tok).is_err());

        let mistyped_template = build(
            &tokens,
            None,
            "llama",
            &[Kv::U32("tokenizer.chat_template", 3)],
        );
        let gguf = GgufFile::from_bytes(&mistyped_template).unwrap();
        assert!(SpecialTokens::from_gguf(&gguf, &tok).is_err());
    }

    #[test]
    fn renders_chatml_multi_turn_with_system_prompt() {
        let msgs = [
            ChatMessage::new("system", "You are helpful."),
            ChatMessage::new("user", "Hi"),
            ChatMessage::new("assistant", "Hello!"),
            ChatMessage::new("user", "Bye"),
        ];
        let text = render_chat_prompt(ChatTemplate::ChatMl, &msgs).unwrap();
        assert_eq!(
            text,
            "<|im_start|>system\nYou are helpful.<|im_end|>\n<|im_start|>user\nHi<|im_end|>\n<|im_start|>assistant\nHello!<|im_end|>\n<|im_start|>user\nBye<|im_end|>\n<|im_start|>assistant\n"
        );
    }

    #[test]
    fn renders_llama3_headers_and_trims_content() {
        let msgs = [
            ChatMessage::new("system", " Be brief. "),
            ChatMessage::new("user", "Hi"),
        ];
        let text = render_chat_prompt(ChatTemplate::Llama3, &msgs).unwrap();
        assert_eq!(
            text,
            "<|begin_of_text|><|start_header_id|>system<|end_header_id|>\n\nBe brief.<|eot_id|><|start_header_id|>user<|end_header_id|>\n\nHi<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n"
        );
    }

    #[test]
    fn renders_plain_role_lines() {
        let msgs = [ChatMessage::new("user", "Hi")];
        assert_eq!(
            render_chat_prompt(ChatTemplate::Plain, &msgs).unwrap(),
            "user: Hi\nassistant:"
        );
        assert!(
            render_chat_prompt(ChatTemplate::Plain, &[ChatMessage::new("bad role", "x")]).is_err()
        );
    }

    #[test]
    fn auto_detects_from_chat_template_metadata_then_vocab() {
        let (tok, s) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        assert_eq!(ChatTemplate::Auto.resolve(&s, &tok), ChatTemplate::ChatMl);
        let (tok, s) = load(&chatml_fixture(None));
        assert_eq!(ChatTemplate::Auto.resolve(&s, &tok), ChatTemplate::ChatMl);

        let (tok, s) = load(&llama3_fixture(Some(LLAMA3_TEMPLATE)));
        assert_eq!(ChatTemplate::Auto.resolve(&s, &tok), ChatTemplate::Llama3);
        let (tok, s) = load(&llama3_fixture(None));
        assert_eq!(ChatTemplate::Auto.resolve(&s, &tok), ChatTemplate::Llama3);

        let bytes = build(&["<unk>", "<s>", "</s>", "a"], None, "llama", &[]);
        let (tok, s) = load(&bytes);
        assert_eq!(ChatTemplate::Auto.resolve(&s, &tok), ChatTemplate::Plain);
        // Explicit choices are never overridden by detection.
        let (tok, s) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        assert_eq!(ChatTemplate::Llama3.resolve(&s, &tok), ChatTemplate::Llama3);
    }

    #[test]
    fn parses_template_names() {
        assert_eq!(ChatTemplate::parse("AUTO").unwrap(), ChatTemplate::Auto);
        assert_eq!(ChatTemplate::parse("chatml").unwrap(), ChatTemplate::ChatMl);
        assert_eq!(ChatTemplate::parse("llama3").unwrap(), ChatTemplate::Llama3);
        assert_eq!(ChatTemplate::parse("plain").unwrap(), ChatTemplate::Plain);
        assert!(ChatTemplate::parse("jinja").is_err());
    }

    #[test]
    fn encodes_chatml_with_special_token_ids() {
        let (tok, _) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        let msgs = [
            ChatMessage::new("system", "You are helpful."),
            ChatMessage::new("user", "Hi"),
        ];
        let ids = encode_chat_prompt(&tok, ChatTemplate::ChatMl, &msgs).unwrap();
        let im_start = tok.token_id("<|im_start|>").unwrap();
        let im_end = tok.token_id("<|im_end|>").unwrap();
        assert_eq!(ids[0], im_start);
        assert_eq!(ids.iter().filter(|&&i| i == im_start).count(), 3);
        assert_eq!(ids.iter().filter(|&&i| i == im_end).count(), 2);
        // No BOS because add_bos_token is false.
        assert_ne!(ids[0], tok.bos_token_id.unwrap());
        let decoded = tok.decode(&ids, false).unwrap();
        assert_eq!(
            decoded,
            render_chat_prompt(ChatTemplate::ChatMl, &msgs).unwrap()
        );
    }

    #[test]
    fn encodes_llama3_starting_with_single_bos() {
        let (tok, _) = load(&llama3_fixture(Some(LLAMA3_TEMPLATE)));
        let msgs = [
            ChatMessage::new("system", "Be brief."),
            ChatMessage::new("user", "Hi"),
        ];
        let ids = encode_chat_prompt(&tok, ChatTemplate::Llama3, &msgs).unwrap();
        assert_eq!(ids[0], tok.token_id("<|begin_of_text|>").unwrap());
        assert_eq!(
            ids.iter()
                .filter(|&&i| Some(i) == tok.token_id("<|begin_of_text|>"))
                .count(),
            1
        );
        assert_eq!(
            ids.iter()
                .filter(|&&i| Some(i) == tok.token_id("<|eot_id|>"))
                .count(),
            2
        );
        let decoded = tok.decode(&ids, false).unwrap();
        assert_eq!(
            decoded,
            render_chat_prompt(ChatTemplate::Llama3, &msgs).unwrap()
        );
    }

    #[test]
    fn chatml_encoding_fails_cleanly_without_chatml_tokens() {
        let bytes = build(&["<unk>", "<s>", "</s>", "a"], None, "llama", &[]);
        let (tok, _) = load(&bytes);
        let msgs = [ChatMessage::new("user", "a")];
        assert!(encode_chat_prompt(&tok, ChatTemplate::ChatMl, &msgs).is_err());
        assert!(encode_chat_prompt(&tok, ChatTemplate::Llama3, &msgs).is_err());
    }

    #[test]
    fn stop_sequence_search_and_partial_suffix() {
        let stops = vec![String::from("END"), String::from("\nUser:")];
        assert_eq!(find_stop_sequence("abc END", &stops), Some(4));
        assert_eq!(find_stop_sequence("x\nUser: y END", &stops), Some(1));
        assert_eq!(find_stop_sequence("nothing", &stops), None);
        assert_eq!(find_stop_sequence("nothing", &[String::new()]), None);

        assert_eq!(partial_stop_suffix_len("abc EN", &stops), 2);
        assert_eq!(partial_stop_suffix_len("abc E", &stops), 1);
        assert_eq!(partial_stop_suffix_len("abc\nUs", &stops), 3);
        assert_eq!(partial_stop_suffix_len("abc", &stops), 0);
        assert_eq!(StopReason::EosToken.name(), "eos_token");
        assert_eq!(StopReason::MaxTokens.name(), "max_tokens");
        assert_eq!(StopReason::StopSequence.name(), "stop_sequence");
    }

    const SMOLLM2_TEMPLATE: &str = "{% for message in messages %}{% if loop.first and messages[0]['role'] != 'system' %}{{ '<|im_start|>system\nYou are a helpful AI assistant named SmolLM, trained by Hugging Face<|im_end|>\n' }}{% endif %}{{'<|im_start|>' + message['role'] + '\n' + message['content'] + '<|im_end|>' + '\n'}}{% endfor %}{% if add_generation_prompt %}{{ '<|im_start|>assistant\n' }}{% endif %}";

    #[test]
    fn extracts_smollm2_default_system_prompt() {
        assert_eq!(
            default_system_prompt_from_template(SMOLLM2_TEMPLATE).as_deref(),
            Some("You are a helpful AI assistant named SmolLM, trained by Hugging Face")
        );
        // Plain ChatML and Llama 3 templates have no default system turn.
        assert_eq!(default_system_prompt_from_template(CHATML_TEMPLATE), None);
        assert_eq!(default_system_prompt_from_template(LLAMA3_TEMPLATE), None);
        // The condition without a literal system turn is not enough.
        assert_eq!(
            default_system_prompt_from_template(
                "{% if messages[0]['role'] != 'system' %}{% endif %}"
            ),
            None
        );

        let (_, special) = load(&chatml_fixture(Some(SMOLLM2_TEMPLATE)));
        assert_eq!(
            special.default_system_prompt.as_deref(),
            Some("You are a helpful AI assistant named SmolLM, trained by Hugging Face")
        );
        // eos <|im_end|> = 2, then <|endoftext|> = 0 from the vocabulary.
        assert_eq!(special.stop_token_ids, vec![2, 0]);
        let (_, plain) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        assert_eq!(plain.default_system_prompt, None);
    }

    #[test]
    fn default_system_prompt_is_inserted_only_without_leading_system_message() {
        let (tok, special) = load(&chatml_fixture(Some(SMOLLM2_TEMPLATE)));
        let template = ChatTemplate::Auto.resolve(&special, &tok);
        assert_eq!(template, ChatTemplate::ChatMl);

        let user_only = [ChatMessage::new("user", "What is the capital of France?")];
        let with_default = apply_default_system_prompt(template, &special, &user_only);
        assert_eq!(with_default.len(), 2);
        assert_eq!(with_default[0].role, "system");
        assert_eq!(
            render_chat_prompt(template, &with_default).unwrap(),
            "<|im_start|>system\nYou are a helpful AI assistant named SmolLM, trained by Hugging Face<|im_end|>\n<|im_start|>user\nWhat is the capital of France?<|im_end|>\n<|im_start|>assistant\n"
        );
        let ids = encode_chat_prompt(&tok, template, &with_default).unwrap();
        let plain_ids = encode_chat_prompt(&tok, template, &user_only).unwrap();
        // The inserted default system turn adds tokens ahead of the user turn.
        assert!(ids.len() > plain_ids.len());
        assert_eq!(ids[0], 1); // <|im_start|>
        assert_eq!(&ids[ids.len() - plain_ids.len()..], &plain_ids[..]);

        // An explicit system message wins over the default.
        let with_system = [
            ChatMessage::new("system", "You are a helpful assistant."),
            ChatMessage::new("user", "Hi"),
        ];
        assert_eq!(
            apply_default_system_prompt(template, &special, &with_system),
            with_system.to_vec()
        );

        // Templates without a default system turn leave user-only conversations unchanged.
        let (_, plain) = load(&chatml_fixture(Some(CHATML_TEMPLATE)));
        assert_eq!(
            apply_default_system_prompt(template, &plain, &user_only),
            user_only.to_vec()
        );
        // Non-ChatML formats never insert it.
        assert_eq!(
            apply_default_system_prompt(ChatTemplate::Plain, &special, &user_only),
            user_only.to_vec()
        );
    }

    #[test]
    fn think_filter_show_and_hide_streaming_and_batch() {
        let sample = "<think>\nstep 1\nstep 2\n</think>\n\nThe capital of France is Paris.";
        assert_eq!(
            strip_think_blocks(sample),
            "The capital of France is Paris."
        );

        let mut f = ThinkFilter::new(ThinkMode::Hide);
        let mut streamed = String::new();
        for ch in sample.chars() {
            let mut buf = [0u8; 4];
            streamed.push_str(&f.push(ch.encode_utf8(&mut buf)));
        }
        streamed.push_str(&f.finish());
        assert_eq!(streamed, "The capital of France is Paris.");

        assert_eq!(
            strip_think_blocks("prefix <think>still thinking"),
            "prefix "
        );

        let mut show = ThinkFilter::new(ThinkMode::Show);
        let mut raw = show.push(sample);
        raw.push_str(&show.finish());
        assert_eq!(raw, sample);
    }
}
