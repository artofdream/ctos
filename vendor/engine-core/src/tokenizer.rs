//! GGUF metadata tokenizer (`no_std` + `alloc`, zero external dependencies).
//!
//! Reads vocabulary tokens, optional BPE merges or SentencePiece scores, token
//! types, pre-tokenizer hints, and special token IDs (`bos`, `eos`, `unk`) from
//! a parsed `GgufFile`. Supports:
//! - SentencePiece BPE (`tokenizer.ggml.model = "llama"`) with `▁` space prefix
//!   and `<0x00>`..`<0xFF>` byte-fallback tokens.
//! - GPT-2 byte-level BPE (`tokenizer.ggml.model = "gpt2"`) with reversible
//!   256-entry byte-to-Unicode mapping, control-token splitting, and pure-Rust
//!   pre-tokenization (`smollm`, `llama3`, and classic `gpt2` rules).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::gguf::GgufFile;

/// GGUF `tokenizer.ggml.token_type` value for control/special tokens.
const TOKEN_TYPE_CONTROL: i32 = 3;

/// Pre-tokenizer digit-splitting mode for GPT-2 byte-level BPE models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gpt2DigitMode {
    /// Split each digit into its own chunk without a leading space (e.g. `smollm`).
    Single,
    /// Group up to 3 digits without a leading space (e.g. `llama3`).
    UpToThree,
    /// Classic GPT-2: optional leading space + 1+ digits.
    RunWithSpace,
}

/// Lightweight tokenizer backed by GGUF `tokenizer.ggml.*` metadata.
#[derive(Debug, Clone)]
pub struct Tokenizer {
    tokens: Vec<String>,
    scores: Option<Vec<f32>>,
    token_types: Option<Vec<i32>>,
    merges: BTreeMap<(String, String), usize>,
    token_to_id: BTreeMap<String, u32>,
    /// Control tokens sorted longest-first for verbatim splitting before BPE.
    control_tokens: Vec<(String, u32)>,
    byte_tokens: [Option<u32>; 256],
    pub bos_token_id: Option<u32>,
    pub eos_token_id: Option<u32>,
    pub unk_token_id: Option<u32>,
    pub model_type: String,
    pub pre_tokenizer: Option<String>,
    pub add_bos_token: bool,
    pub add_eos_token: bool,
    pub add_space_prefix: bool,
    uses_sp_space: bool,
    uses_gpt2_bytes: bool,
}

impl Tokenizer {
    /// Build a tokenizer from `tokenizer.ggml.*` metadata in a parsed GGUF file.
    pub fn from_gguf(gguf: &GgufFile<'_>) -> Result<Self, EngineError> {
        let tokens = gguf
            .get_string_array("tokenizer.ggml.tokens")?
            .ok_or_else(|| {
                EngineError::InvalidModel(String::from("missing metadata 'tokenizer.ggml.tokens'"))
            })?;
        if tokens.is_empty() {
            return Err(EngineError::InvalidModel(String::from(
                "tokenizer.ggml.tokens must not be empty",
            )));
        }

        let scores = gguf.get_f32_array("tokenizer.ggml.scores")?;
        if let Some(ref sc) = scores
            && sc.len() != tokens.len()
        {
            return Err(EngineError::InvalidModel(format!(
                "tokenizer.ggml.scores length ({}) != tokens length ({})",
                sc.len(),
                tokens.len()
            )));
        }

        let token_types = gguf.get_i32_array("tokenizer.ggml.token_type")?;
        if let Some(ref tt) = token_types
            && tt.len() != tokens.len()
        {
            return Err(EngineError::InvalidModel(format!(
                "tokenizer.ggml.token_type length ({}) != tokens length ({})",
                tt.len(),
                tokens.len()
            )));
        }

        let mut merges = BTreeMap::new();
        if let Some(merge_lines) = gguf.get_string_array("tokenizer.ggml.merges")? {
            for (rank, line) in merge_lines.into_iter().enumerate() {
                if let Some((a, b)) = line.split_once(' ') {
                    merges.insert((String::from(a), String::from(b)), rank);
                }
            }
        }

        let mut token_to_id = BTreeMap::new();
        let mut byte_tokens = [None; 256];
        let mut control_tokens = Vec::new();
        for (idx, piece) in tokens.iter().enumerate() {
            let id = u32::try_from(idx).map_err(|_| EngineError::Overflow("vocab size"))?;
            token_to_id.entry(piece.clone()).or_insert(id);
            if let Some(b) = parse_byte_token(piece) {
                byte_tokens[usize::from(b)] = Some(id);
            }
            if let Some(ref tt) = token_types
                && tt[idx] == TOKEN_TYPE_CONTROL
                && !piece.is_empty()
            {
                control_tokens.push((piece.clone(), id));
            }
        }
        // Longest control token first so overlapping prefixes match greedily.
        control_tokens.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.1.cmp(&b.1)));

        let vocab_len = tokens.len();
        let validate_opt_id = |key: &str| -> Result<Option<u32>, EngineError> {
            match gguf.get_u32(key) {
                // GGUF files commonly encode an unset optional token ID as u32::MAX.
                Some(u32::MAX) | None => Ok(None),
                Some(id) => {
                    if (id as usize) >= vocab_len {
                        return Err(EngineError::InvalidModel(format!(
                            "metadata '{key}'={id} is out of range for vocab size {vocab_len}"
                        )));
                    }
                    Ok(Some(id))
                }
            }
        };

        let bos_token_id = validate_opt_id("tokenizer.ggml.bos_token_id")?;
        let eos_token_id = validate_opt_id("tokenizer.ggml.eos_token_id")?;
        let unk_token_id = validate_opt_id("tokenizer.ggml.unknown_token_id")?;
        let model_type = String::from(gguf.get_str("tokenizer.ggml.model").unwrap_or("llama"));
        let pre_tokenizer = gguf.get_str("tokenizer.ggml.pre").map(String::from);

        let uses_gpt2_bytes = model_type == "gpt2";
        let uses_sp_space =
            !uses_gpt2_bytes && token_to_id.contains_key("▁") && !token_to_id.contains_key(" ");

        let add_bos_token = gguf
            .get_bool("tokenizer.ggml.add_bos_token")
            .unwrap_or(bos_token_id.is_some());
        let add_eos_token = gguf
            .get_bool("tokenizer.ggml.add_eos_token")
            .unwrap_or(false);
        let add_space_prefix = gguf
            .get_bool("tokenizer.ggml.add_space_prefix")
            .unwrap_or(uses_sp_space);

        Ok(Self {
            tokens,
            scores,
            token_types,
            merges,
            token_to_id,
            control_tokens,
            byte_tokens,
            bos_token_id,
            eos_token_id,
            unk_token_id,
            model_type,
            pre_tokenizer,
            add_bos_token,
            add_eos_token,
            add_space_prefix,
            uses_sp_space,
            uses_gpt2_bytes,
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.tokens.len()
    }

    pub fn token_piece(&self, id: u32) -> Option<&str> {
        self.tokens.get(id as usize).map(String::as_str)
    }

    /// Vocabulary ID of an exact token piece (for example `<|im_end|>`), if present.
    pub fn token_id(&self, piece: &str) -> Option<u32> {
        self.token_to_id.get(piece).copied()
    }

    /// Whether metadata requests prepending `bos_token_id` by default.
    pub fn default_add_bos(&self) -> bool {
        self.add_bos_token
    }

    /// Encode UTF-8 text using the model's metadata default for BOS insertion.
    pub fn encode_default(&self, text: &str) -> Result<Vec<u32>, EngineError> {
        self.encode(text, self.add_bos_token)
    }

    /// Encode UTF-8 text into token IDs.
    pub fn encode(&self, text: &str, add_bos: bool) -> Result<Vec<u32>, EngineError> {
        let mut out = Vec::new();
        if add_bos && let Some(bos) = self.bos_token_id {
            out.push(bos);
        }
        if text.is_empty() {
            return Ok(out);
        }

        if self.uses_gpt2_bytes {
            self.encode_gpt2(text, &mut out)?;
            return Ok(out);
        }

        let normalized: String = if self.uses_sp_space {
            let mut s = String::with_capacity(text.len() + 3);
            if self.add_space_prefix && !text.starts_with('▁') {
                s.push('▁');
            }
            for ch in text.chars() {
                if ch == ' ' {
                    s.push('▁');
                } else {
                    s.push(ch);
                }
            }
            s
        } else {
            String::from(text)
        };

        if !self.merges.is_empty() {
            self.encode_bpe_merges(&normalized, &mut out)?;
        } else if let Some(ref scores) = self.scores {
            self.encode_score_merges(&normalized, scores, &mut out)?;
        } else {
            self.encode_greedy_longest(&normalized, &mut out)?;
        }

        Ok(out)
    }

    fn gpt2_digit_mode(&self) -> Gpt2DigitMode {
        match self.pre_tokenizer.as_deref() {
            Some("smollm" | "qwen2" | "deepseek-r1-qwen") => Gpt2DigitMode::Single,
            Some("llama3" | "llama-bpe") => Gpt2DigitMode::UpToThree,
            _ => Gpt2DigitMode::RunWithSpace,
        }
    }

    fn encode_gpt2(&self, text: &str, out: &mut Vec<u32>) -> Result<(), EngineError> {
        let digit_mode = self.gpt2_digit_mode();
        let mut pos = 0usize;
        while pos < text.len() {
            // Check for an exact control token (e.g. <|im_start|>, <|im_end|>) at current offset.
            if let Some((tok_len, tok_id)) = self.match_control_token(&text[pos..]) {
                out.push(tok_id);
                pos += tok_len;
                continue;
            }
            // Find the earliest upcoming control token to bound the plain-text span.
            let next_ctrl = self.find_next_control_offset(&text[pos..]);
            let span = &text[pos..pos + next_ctrl];
            for chunk in pretokenize_gpt2(span, digit_mode) {
                self.encode_gpt2_chunk(chunk, out)?;
            }
            pos += next_ctrl;
        }
        Ok(())
    }

    fn match_control_token(&self, rest: &str) -> Option<(usize, u32)> {
        for (piece, id) in &self.control_tokens {
            if rest.starts_with(piece.as_str()) {
                return Some((piece.len(), *id));
            }
        }
        None
    }

    fn find_next_control_offset(&self, rest: &str) -> usize {
        if self.control_tokens.is_empty() {
            return rest.len();
        }
        let mut earliest = rest.len();
        for (piece, _) in &self.control_tokens {
            if let Some(idx) = rest.find(piece.as_str())
                && idx < earliest
            {
                earliest = idx;
            }
        }
        earliest
    }

    fn encode_gpt2_chunk(&self, chunk: &str, out: &mut Vec<u32>) -> Result<(), EngineError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let mut syms: Vec<String> = Vec::with_capacity(chunk.len());
        let mut char_buf = [0u8; 4];
        for &b in chunk.as_bytes() {
            let ch = byte_to_gpt2_char(b);
            syms.push(String::from(ch.encode_utf8(&mut char_buf)));
        }
        self.apply_bpe_merges(&mut syms);
        for s in syms {
            if let Some(&id) = self.token_to_id.get(&s) {
                out.push(id);
            } else if let Some(unk) = self.unk_token_id {
                out.push(unk);
            } else {
                return Err(EngineError::InvalidArgument(format!(
                    "GPT-2 BPE token '{s}' not in vocab"
                )));
            }
        }
        Ok(())
    }

    fn apply_bpe_merges(&self, syms: &mut Vec<String>) {
        if self.merges.is_empty() || syms.len() < 2 {
            return;
        }
        loop {
            let mut best_rank = usize::MAX;
            let mut best_idx = None;
            for i in 0..syms.len() - 1 {
                let key = (syms[i].clone(), syms[i + 1].clone());
                if let Some(&rank) = self.merges.get(&key)
                    && rank < best_rank
                {
                    best_rank = rank;
                    best_idx = Some(i);
                }
            }
            let Some(idx) = best_idx else {
                break;
            };
            let mut merged = syms[idx].clone();
            merged.push_str(&syms[idx + 1]);
            if self.token_to_id.contains_key(&merged) {
                syms[idx] = merged;
                syms.remove(idx + 1);
            } else {
                break;
            }
            if syms.len() < 2 {
                break;
            }
        }
    }

    fn push_initial_symbols(&self, text: &str) -> Result<Vec<String>, EngineError> {
        let mut symbols = Vec::new();
        let mut char_buf = [0u8; 4];
        for ch in text.chars() {
            let s = ch.encode_utf8(&mut char_buf);
            if self.token_to_id.contains_key(s) {
                symbols.push(String::from(s));
            } else {
                for &b in s.as_bytes() {
                    if let Some(id) = self.byte_tokens[usize::from(b)] {
                        symbols.push(self.tokens[id as usize].clone());
                    } else if let Some(unk) = self.unk_token_id {
                        symbols.push(self.tokens[unk as usize].clone());
                    } else {
                        return Err(EngineError::InvalidArgument(format!(
                            "byte 0x{b:02X} has no token or unk fallback in vocabulary"
                        )));
                    }
                }
            }
        }
        Ok(symbols)
    }

    fn encode_bpe_merges(&self, text: &str, out: &mut Vec<u32>) -> Result<(), EngineError> {
        let mut syms = self.push_initial_symbols(text)?;
        self.apply_bpe_merges(&mut syms);
        for s in syms {
            let id = self.token_to_id.get(&s).copied().ok_or_else(|| {
                EngineError::InvalidArgument(format!("merged token '{s}' not in vocab"))
            })?;
            out.push(id);
        }
        Ok(())
    }

    fn encode_score_merges(
        &self,
        text: &str,
        scores: &[f32],
        out: &mut Vec<u32>,
    ) -> Result<(), EngineError> {
        let syms = self.push_initial_symbols(text)?;
        let mut ids: Vec<u32> = Vec::with_capacity(syms.len());
        for s in syms {
            let id = self.token_to_id.get(&s).copied().ok_or_else(|| {
                EngineError::InvalidArgument(format!("symbol '{s}' not in vocab"))
            })?;
            ids.push(id);
        }

        let mut merged_buf = String::new();
        loop {
            let mut best_score = f32::NEG_INFINITY;
            let mut best_idx = None;
            let mut best_id = 0u32;

            for i in 0..ids.len().saturating_sub(1) {
                merged_buf.clear();
                merged_buf.push_str(&self.tokens[ids[i] as usize]);
                merged_buf.push_str(&self.tokens[ids[i + 1] as usize]);
                if let Some(&cand_id) = self.token_to_id.get(&merged_buf) {
                    let score = scores[cand_id as usize];
                    if score > best_score {
                        best_score = score;
                        best_idx = Some(i);
                        best_id = cand_id;
                    }
                }
            }

            let Some(idx) = best_idx else {
                break;
            };
            ids[idx] = best_id;
            ids.remove(idx + 1);
        }

        out.extend_from_slice(&ids);
        Ok(())
    }

    fn encode_greedy_longest(&self, text: &str, out: &mut Vec<u32>) -> Result<(), EngineError> {
        let bytes = text.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            let rest = &text[pos..];
            let mut matched_len = 0usize;
            let mut matched_id = None;

            // Scan char boundaries up to a reasonable token length (64 bytes).
            let mut end = 0;
            for ch in rest.chars() {
                end += ch.len_utf8();
                if end > 64 {
                    break;
                }
                if let Some(&id) = self.token_to_id.get(&rest[..end]) {
                    matched_len = end;
                    matched_id = Some(id);
                }
            }

            if let Some(id) = matched_id {
                out.push(id);
                pos += matched_len;
            } else {
                let ch = rest.chars().next().unwrap();
                for &b in &bytes[pos..pos + ch.len_utf8()] {
                    if let Some(id) = self.byte_tokens[usize::from(b)] {
                        out.push(id);
                    } else if let Some(unk) = self.unk_token_id {
                        out.push(unk);
                    } else {
                        return Err(EngineError::InvalidArgument(format!(
                            "cannot tokenize byte 0x{b:02X} at offset {pos}"
                        )));
                    }
                }
                pos += ch.len_utf8();
            }
        }
        Ok(())
    }

    fn is_control_token(&self, id: u32) -> bool {
        if Some(id) == self.bos_token_id || Some(id) == self.eos_token_id {
            return true;
        }
        if let Some(ref tt) = self.token_types
            && let Some(&t) = tt.get(id as usize)
        {
            return t == TOKEN_TYPE_CONTROL;
        }
        false
    }

    /// Decode token IDs into a UTF-8 string.
    ///
    /// If `skip_special` is true, `bos_token_id`, `eos_token_id`, and control
    /// tokens (`token_type == 3`) are omitted. Invalid UTF-8 is replaced with
    /// `U+FFFD`; use [`Tokenizer::decode_bytes`] when streaming output piece by
    /// piece, so that a multi-byte character split across tokens can be buffered.
    pub fn decode(&self, tokens: &[u32], skip_special: bool) -> Result<String, EngineError> {
        let raw_bytes = self.decode_bytes(tokens, skip_special)?;
        Ok(String::from(String::from_utf8_lossy(&raw_bytes).as_ref()))
    }

    /// Decode token IDs into the raw bytes they represent, before UTF-8 validation.
    ///
    /// Same rules as [`Tokenizer::decode`]. Concatenating the bytes of consecutive
    /// token groups gives the bytes of the whole sequence, except for the
    /// SentencePiece leading-space strip, which depends on whether the sequence
    /// starts with BOS.
    pub fn decode_bytes(&self, tokens: &[u32], skip_special: bool) -> Result<Vec<u8>, EngineError> {
        let mut raw_bytes: Vec<u8> = Vec::new();
        let starts_with_bos =
            self.bos_token_id.is_some() && tokens.first().copied() == self.bos_token_id;

        for &id in tokens {
            if skip_special && self.is_control_token(id) {
                continue;
            }
            let piece = self.tokens.get(id as usize).ok_or_else(|| {
                EngineError::InvalidArgument(format!(
                    "token id {id} out of range for vocab size {}",
                    self.tokens.len()
                ))
            })?;
            if self.uses_gpt2_bytes {
                if self.is_control_token(id) {
                    raw_bytes.extend_from_slice(piece.as_bytes());
                } else {
                    for ch in piece.chars() {
                        if let Some(b) = gpt2_char_to_byte(ch) {
                            raw_bytes.push(b);
                        } else {
                            let mut buf = [0u8; 4];
                            raw_bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                }
            } else if let Some(b) = parse_byte_token(piece) {
                raw_bytes.push(b);
            } else if self.uses_sp_space {
                raw_bytes.extend_from_slice(piece.replace('▁', " ").as_bytes());
            } else {
                raw_bytes.extend_from_slice(piece.as_bytes());
            }
        }

        // SentencePiece prepends a synthetic '▁' after BOS; strip that single
        // leading space when decoding a BOS-prefixed sequence.
        if self.uses_sp_space
            && self.add_space_prefix
            && starts_with_bos
            && raw_bytes.first() == Some(&b' ')
        {
            raw_bytes.remove(0);
        }

        Ok(raw_bytes)
    }
}

/// Reversible GPT-2 byte-to-Unicode mapping (Radford et al. 2019).
///
/// Printable byte ranges `0x21..=0x7E`, `0xA1..=0xAC`, and `0xAE..=0xFF` map
/// directly to their Unicode code point; the remaining 68 bytes map contiguously
/// to `U+0100..=U+0143`.
pub(crate) fn byte_to_gpt2_char(b: u8) -> char {
    if is_gpt2_direct_byte(b) {
        return char::from(b);
    }
    let mut offset = 0u32;
    for candidate in 0u8..b {
        if !is_gpt2_direct_byte(candidate) {
            offset += 1;
        }
    }
    char::from_u32(0x0100 + offset).expect("valid GPT-2 unicode codepoint")
}

/// Inverse of `byte_to_gpt2_char`.
fn gpt2_char_to_byte(ch: char) -> Option<u8> {
    let cp = u32::from(ch);
    if cp <= 0xFF {
        let b = cp as u8;
        if is_gpt2_direct_byte(b) {
            return Some(b);
        }
        return None;
    }
    if (0x0100..=0x0143).contains(&cp) {
        let target = cp - 0x0100;
        let mut seen = 0u32;
        for b in 0u8..=255u8 {
            if !is_gpt2_direct_byte(b) {
                if seen == target {
                    return Some(b);
                }
                seen += 1;
            }
        }
    }
    None
}

const fn is_gpt2_direct_byte(b: u8) -> bool {
    (b >= b'!' && b <= b'~') || (b >= 0xA1 && b <= 0xAC) || b >= 0xAE
}

/// Pure-Rust `no_std` GPT-2 / SmolLM / Llama-3 pre-tokenizer.
fn pretokenize_gpt2(text: &str, digit_mode: Gpt2DigitMode) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut pos = 0usize;
    let bytes = text.as_bytes();

    while pos < text.len() {
        let rest = &text[pos..];

        // 1. English contractions: 's, 't, 're, 've, 'm, 'll, 'd (case-insensitive)
        if let Some(len) = match_contraction(rest) {
            chunks.push(&text[pos..pos + len]);
            pos += len;
            continue;
        }

        let first = rest.chars().next().unwrap();

        // 2. Digits when digit_mode splits digits without leading space
        if first.is_numeric() && digit_mode != Gpt2DigitMode::RunWithSpace {
            let max_digits = match digit_mode {
                Gpt2DigitMode::Single => 1,
                Gpt2DigitMode::UpToThree => 3,
                Gpt2DigitMode::RunWithSpace => usize::MAX,
            };
            let mut end = 0usize;
            let mut count = 0usize;
            for ch in rest.chars() {
                if ch.is_numeric() && count < max_digits {
                    end += ch.len_utf8();
                    count += 1;
                } else {
                    break;
                }
            }
            chunks.push(&text[pos..pos + end]);
            pos += end;
            continue;
        }

        // 3a. Llama-3 / Qwen2 word rule: [^\r\n\p{L}\p{N}]?\p{L}+
        // Attaches a single non-letter, non-digit, non-newline prefix (such as
        // space, '-', '(', '.', '/') to the following letter run.
        if digit_mode != Gpt2DigitMode::RunWithSpace
            && first != '\r'
            && first != '\n'
            && !first.is_alphabetic()
            && !first.is_numeric()
            && pos + first.len_utf8() < text.len()
        {
            let after_first = &text[pos + first.len_utf8()..];
            let next_ch = after_first.chars().next().unwrap();
            if next_ch.is_alphabetic() {
                let mut end = first.len_utf8();
                for ch in after_first.chars() {
                    if ch.is_alphabetic() {
                        end += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                chunks.push(&text[pos..pos + end]);
                pos += end;
                continue;
            }
        }

        // 3b. Optional single leading ASCII space + letters / digits / punctuation
        if first == ' ' && pos + 1 < text.len() {
            let after_space = &text[pos + 1..];
            let next_ch = after_space.chars().next().unwrap();
            if next_ch.is_alphabetic() {
                let mut end = 1usize;
                for ch in after_space.chars() {
                    if ch.is_alphabetic() {
                        end += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                chunks.push(&text[pos..pos + end]);
                pos += end;
                continue;
            }
            if next_ch.is_numeric() && digit_mode == Gpt2DigitMode::RunWithSpace {
                let mut end = 1usize;
                for ch in after_space.chars() {
                    if ch.is_numeric() {
                        end += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                chunks.push(&text[pos..pos + end]);
                pos += end;
                continue;
            }
            if !next_ch.is_whitespace() && !next_ch.is_alphabetic() && !next_ch.is_numeric() {
                let mut end = 1usize;
                for ch in after_space.chars() {
                    if !ch.is_whitespace() && !ch.is_alphabetic() && !ch.is_numeric() {
                        end += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                chunks.push(&text[pos..pos + end]);
                pos += end;
                continue;
            }
        }

        // 4. Letters run (no leading space)
        if first.is_alphabetic() {
            let mut end = 0usize;
            for ch in rest.chars() {
                if ch.is_alphabetic() {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            chunks.push(&text[pos..pos + end]);
            pos += end;
            continue;
        }

        // 5. Classic GPT-2 digit run (no leading space)
        if first.is_numeric() {
            let mut end = 0usize;
            for ch in rest.chars() {
                if ch.is_numeric() {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            chunks.push(&text[pos..pos + end]);
            pos += end;
            continue;
        }

        // 6. Punctuation / symbol run (no leading space)
        if !first.is_whitespace() {
            let mut end = 0usize;
            for ch in rest.chars() {
                if !ch.is_whitespace() && !ch.is_alphabetic() && !ch.is_numeric() {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            chunks.push(&text[pos..pos + end]);
            pos += end;
            continue;
        }

        // 7. Whitespace runs:
        //    - Newlines end a whitespace chunk (\s*[\r\n]+)
        //    - Otherwise \s+(?!\S): if multiple spaces precede a non-space, leave
        //      the final single space for the following word/punctuation chunk
        //      (unless the next char is a digit in a NoSpace digit mode).
        let mut ws_end = 0usize;
        let mut last_ws_start = 0usize;
        let mut saw_newline = false;
        for (idx, ch) in rest.char_indices() {
            if !ch.is_whitespace() {
                break;
            }
            if ch == '\r' || ch == '\n' {
                saw_newline = true;
                ws_end = idx + ch.len_utf8();
                // Consume consecutive newlines into the same chunk
                let after = &rest[ws_end..];
                for nch in after.chars() {
                    if nch == '\r' || nch == '\n' {
                        ws_end += nch.len_utf8();
                    } else {
                        break;
                    }
                }
                break;
            }
            last_ws_start = idx;
            ws_end = idx + ch.len_utf8();
        }

        if !saw_newline && ws_end < rest.len() && last_ws_start > 0 {
            let following = rest[ws_end..].chars().next().unwrap();
            let can_attach_space = following.is_alphabetic()
                || (!following.is_numeric() && !following.is_whitespace())
                || (following.is_numeric() && digit_mode == Gpt2DigitMode::RunWithSpace);
            if can_attach_space && bytes[pos + last_ws_start] == b' ' {
                ws_end = last_ws_start;
            }
        }

        chunks.push(&text[pos..pos + ws_end]);
        pos += ws_end;
    }

    chunks
}

fn match_contraction(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    if b.len() < 2 || b[0] != b'\'' {
        return None;
    }
    if b.len() >= 3 {
        let two = [b[1].to_ascii_lowercase(), b[2].to_ascii_lowercase()];
        if matches!(&two, b"re" | b"ve" | b"ll") {
            return Some(3);
        }
    }
    let one = b[1].to_ascii_lowercase();
    if matches!(one, b's' | b't' | b'm' | b'd') {
        return Some(2);
    }
    None
}

/// Parse a GGUF byte-fallback token of the exact form `<0xXX>`.
fn parse_byte_token(piece: &str) -> Option<u8> {
    let b = piece.as_bytes();
    if b.len() == 6 && b[0] == b'<' && b[1] == b'0' && b[2] == b'x' && b[5] == b'>' {
        let hi = hex_nibble(b[3])?;
        let lo = hex_nibble(b[4])?;
        return Some((hi << 4) | lo);
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

use crate::lm::memory::{TokenizerMemory, btree_nodes, cap};

impl Tokenizer {
    /// Heap memory owned by the tokenizer. Walks the vocabulary without allocating.
    pub fn memory_breakdown(&self) -> TokenizerMemory {
        let crate::tokenizer::Tokenizer {
            tokens,
            scores,
            token_types,
            merges,
            token_to_id,
            control_tokens,
            byte_tokens: _,
            bos_token_id: _,
            eos_token_id: _,
            unk_token_id: _,
            model_type,
            pre_tokenizer,
            add_bos_token: _,
            add_eos_token: _,
            add_space_prefix: _,
            uses_sp_space: _,
            uses_gpt2_bytes: _,
        } = self;
        let mut exact = cap(tokens)
            + tokens.iter().map(String::capacity).sum::<usize>()
            + scores.as_ref().map_or(0, cap)
            + token_types.as_ref().map_or(0, cap)
            + cap(control_tokens)
            + control_tokens
                .iter()
                .map(|(s, _)| s.capacity())
                .sum::<usize>()
            + model_type.capacity()
            + pre_tokenizer.as_ref().map_or(0, String::capacity);
        exact += merges
            .keys()
            .map(|(a, b)| a.capacity() + b.capacity())
            .sum::<usize>();
        exact += token_to_id.keys().map(String::capacity).sum::<usize>();
        TokenizerMemory {
            exact_bytes: exact,
            estimated_tree_bytes: btree_nodes::<(String, String), usize>(merges.len())
                + btree_nodes::<String, u32>(token_to_id.len()),
        }
    }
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

    fn build_tokenizer_gguf() -> Vec<u8> {
        let mut tokens: Vec<String> = Vec::new();
        tokens.push(String::from("<unk>")); // 0
        tokens.push(String::from("<bos>")); // 1
        tokens.push(String::from("<eos>")); // 2
        // Byte fallback tokens 0..=255 -> IDs 3..=258
        for b in 0u8..=255 {
            tokens.push(format!("<0x{b:02X}>"));
        }
        // Multi-char tokens -> IDs 259..
        for word in ["Hello", " world", "2026", "Rust", "café"] {
            tokens.push(String::from(word));
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // 0 tensors
        buf.extend_from_slice(&4u64.to_le_bytes()); // 4 KV

        // tokens
        push_str(&mut buf, "tokenizer.ggml.tokens");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&(tokens.len() as u64).to_le_bytes());
        for t in &tokens {
            push_str(&mut buf, t);
        }

        // bos
        push_str(&mut buf, "tokenizer.ggml.bos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());

        // eos
        push_str(&mut buf, "tokenizer.ggml.eos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());

        // unk
        push_str(&mut buf, "tokenizer.ggml.unknown_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());

        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        buf
    }

    fn build_sentencepiece_gguf() -> Vec<u8> {
        let tokens = [
            "<unk>", "<s>", "</s>", "▁", "O", "n", "c", "e", "▁O", "▁On", "▁Onc", "▁Once", "Once",
            "▁u", "u", "p", "o", "▁upon", "▁up", "▁upo",
        ];
        let scores: Vec<f32> = vec![
            0.0, 0.0, 0.0, -10.0, -9.0, -9.0, -9.0, -9.0, -5.0, -4.0, -3.0, -1.0, -2.0, -5.0, -9.0,
            -9.0, -9.0, -1.0, -4.0, -3.0,
        ];

        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&6u64.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.model");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "llama");

        push_str(&mut buf, "tokenizer.ggml.tokens");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&(tokens.len() as u64).to_le_bytes());
        for t in tokens {
            push_str(&mut buf, t);
        }

        push_str(&mut buf, "tokenizer.ggml.scores");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&6u32.to_le_bytes());
        buf.extend_from_slice(&(scores.len() as u64).to_le_bytes());
        for s in scores {
            buf.extend_from_slice(&s.to_le_bytes());
        }

        push_str(&mut buf, "tokenizer.ggml.bos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.eos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.unknown_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes()); // sentinel unset

        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        buf
    }

    fn build_gpt2_smollm_gguf() -> Vec<u8> {
        // Vocab: 0=<|endoftext|>, 1=<|im_start|>, 2=<|im_end|>, then all 256 GPT-2 byte chars,
        // then merged tokens: "He", "llo", "Hello", "Ġw", "or", "ld", "Ġworld".
        let mut tokens: Vec<String> = vec![
            String::from("<|endoftext|>"),
            String::from("<|im_start|>"),
            String::from("<|im_end|>"),
        ];
        let mut token_types: Vec<i32> = vec![3, 3, 3];
        let mut char_buf = [0u8; 4];
        for b in 0u8..=255u8 {
            tokens.push(String::from(
                byte_to_gpt2_char(b).encode_utf8(&mut char_buf),
            ));
            token_types.push(1);
        }
        for extra in [
            "He", "ll", "llo", "Hello", "Ġw", "or", "ld", "Ġwor", "Ġworld",
        ] {
            tokens.push(String::from(extra));
            token_types.push(1);
        }
        let merges = [
            "H e", "l l", "ll o", "He llo", "Ġ w", "o r", "l d", "Ġw or", "Ġwor ld",
        ];

        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&9u64.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.model");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "gpt2");

        push_str(&mut buf, "tokenizer.ggml.pre");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "smollm");

        push_str(&mut buf, "tokenizer.ggml.add_bos_token");
        buf.extend_from_slice(&7u32.to_le_bytes());
        buf.push(0); // false

        push_str(&mut buf, "tokenizer.ggml.bos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.eos_token_id");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());

        push_str(&mut buf, "tokenizer.ggml.tokens");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&(tokens.len() as u64).to_le_bytes());
        for t in &tokens {
            push_str(&mut buf, t);
        }

        push_str(&mut buf, "tokenizer.ggml.token_type");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&5u32.to_le_bytes()); // INT32
        buf.extend_from_slice(&(token_types.len() as u64).to_le_bytes());
        for tt in &token_types {
            buf.extend_from_slice(&tt.to_le_bytes());
        }

        push_str(&mut buf, "tokenizer.ggml.merges");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&(merges.len() as u64).to_le_bytes());
        for m in merges {
            push_str(&mut buf, m);
        }

        push_str(&mut buf, "tokenizer.ggml.add_space_prefix");
        buf.extend_from_slice(&7u32.to_le_bytes());
        buf.push(0); // false

        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        buf
    }

    #[test]
    fn round_trips_ascii_digits_spaces_and_utf8() {
        let bytes = build_tokenizer_gguf();
        let gguf = GgufFile::from_bytes(&bytes).unwrap();
        let tok = Tokenizer::from_gguf(&gguf).unwrap();

        for text in [
            "Hello world",
            "Rust 2026: 0123456789",
            "   leading and trailing spaces   ",
            "café naïve Øslo 日本語",
        ] {
            let ids = tok.encode(text, true).unwrap();
            assert_eq!(ids[0], 1); // BOS
            let decoded = tok.decode(&ids, true).unwrap();
            assert_eq!(decoded, text);
        }
    }

    #[test]
    fn sentencepiece_adds_space_prefix_and_handles_sentinel_unk() {
        let bytes = build_sentencepiece_gguf();
        let gguf = GgufFile::from_bytes(&bytes).unwrap();
        let tok = Tokenizer::from_gguf(&gguf).unwrap();

        assert!(tok.add_bos_token);
        assert!(tok.add_space_prefix);
        assert_eq!(tok.unk_token_id, None);

        // "Once upon" -> [BOS(1), ▁Once(11), ▁upon(16)]
        let ids = tok.encode_default("Once upon").unwrap();
        assert_eq!(ids, vec![1, 11, 17]);
        // Full BOS sequence strips synthetic leading space
        assert_eq!(tok.decode(&ids, true).unwrap(), "Once upon");
        // Continuation without BOS preserves leading space
        assert_eq!(tok.decode(&[17], true).unwrap(), " upon");
    }

    #[test]
    fn gpt2_byte_bpe_round_trips_and_splits_control_tokens_and_digits() {
        let bytes = build_gpt2_smollm_gguf();
        let gguf = GgufFile::from_bytes(&bytes).unwrap();
        let tok = Tokenizer::from_gguf(&gguf).unwrap();

        assert!(!tok.default_add_bos());
        assert_eq!(tok.pre_tokenizer.as_deref(), Some("smollm"));

        // Reversible byte-to-unicode bijection across all 256 bytes
        for b in 0u8..=255u8 {
            assert_eq!(gpt2_char_to_byte(byte_to_gpt2_char(b)), Some(b));
        }

        // Control tokens + merges + single-digit smollm split + UTF-8
        let prompt = "<|im_start|>Hello world 2026 café<|im_end|>";
        let ids = tok.encode_default(prompt).unwrap();
        assert_eq!(ids[0], 1); // <|im_start|>
        assert_eq!(*ids.last().unwrap(), 2); // <|im_end|>
        assert_eq!(tok.decode(&ids, true).unwrap(), "Hello world 2026 café");
        assert_eq!(tok.decode(&ids, false).unwrap(), prompt);
    }
}
