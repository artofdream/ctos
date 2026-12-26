//! GGUF metadata tokenizer (`no_std` + `alloc`, zero external dependencies).
//!
//! Reads vocabulary tokens, optional BPE merges or SentencePiece scores, and
//! special token IDs (`bos`, `eos`, `unk`) from a parsed `GgufFile`. Supports
//! byte-fallback tokens (`<0x00>`..`<0xFF>`) so arbitrary UTF-8 strings
//! round-trip cleanly.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::gguf::GgufFile;

/// Lightweight tokenizer backed by GGUF `tokenizer.ggml.*` metadata.
#[derive(Debug, Clone)]
pub struct Tokenizer {
    tokens: Vec<String>,
    scores: Option<Vec<f32>>,
    merges: BTreeMap<(String, String), usize>,
    token_to_id: BTreeMap<String, u32>,
    byte_tokens: [Option<u32>; 256],
    pub bos_token_id: Option<u32>,
    pub eos_token_id: Option<u32>,
    pub unk_token_id: Option<u32>,
    pub model_type: String,
    uses_sp_space: bool,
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
        for (idx, piece) in tokens.iter().enumerate() {
            let id = u32::try_from(idx).map_err(|_| EngineError::Overflow("vocab size"))?;
            token_to_id.entry(piece.clone()).or_insert(id);
            if let Some(b) = parse_byte_token(piece) {
                byte_tokens[usize::from(b)] = Some(id);
            }
        }

        let vocab_len = tokens.len();
        let validate_opt_id = |key: &str| -> Result<Option<u32>, EngineError> {
            match gguf.get_u32(key) {
                Some(id) => {
                    if (id as usize) >= vocab_len {
                        return Err(EngineError::InvalidModel(format!(
                            "metadata '{key}'={id} is out of range for vocab size {vocab_len}"
                        )));
                    }
                    Ok(Some(id))
                }
                None => Ok(None),
            }
        };

        let bos_token_id = validate_opt_id("tokenizer.ggml.bos_token_id")?;
        let eos_token_id = validate_opt_id("tokenizer.ggml.eos_token_id")?;
        let unk_token_id = validate_opt_id("tokenizer.ggml.unknown_token_id")?;
        let model_type = String::from(gguf.get_str("tokenizer.ggml.model").unwrap_or("llama"));
        let uses_sp_space = token_to_id.contains_key("▁") && !token_to_id.contains_key(" ");

        Ok(Self {
            tokens,
            scores,
            merges,
            token_to_id,
            byte_tokens,
            bos_token_id,
            eos_token_id,
            unk_token_id,
            model_type,
            uses_sp_space,
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.tokens.len()
    }

    pub fn token_piece(&self, id: u32) -> Option<&str> {
        self.tokens.get(id as usize).map(String::as_str)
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

        let normalized: String = if self.uses_sp_space {
            text.replace(' ', "▁")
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
        loop {
            let mut best_rank = usize::MAX;
            let mut best_idx = None;
            for i in 0..syms.len().saturating_sub(1) {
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
        }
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
                if let Some(&id) = self.token_to_id.get(&merged_buf) {
                    let sc = scores[id as usize];
                    if sc > best_score {
                        best_score = sc;
                        best_idx = Some(i);
                        best_id = id;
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

    /// Decode token IDs into a UTF-8 string.
    ///
    /// If `skip_special` is true, `bos_token_id` and `eos_token_id` are omitted.
    pub fn decode(&self, tokens: &[u32], skip_special: bool) -> Result<String, EngineError> {
        let mut raw_bytes: Vec<u8> = Vec::new();
        for &id in tokens {
            if skip_special && (Some(id) == self.bos_token_id || Some(id) == self.eos_token_id) {
                continue;
            }
            let piece = self.tokens.get(id as usize).ok_or_else(|| {
                EngineError::InvalidArgument(format!(
                    "token id {id} out of range for vocab size {}",
                    self.tokens.len()
                ))
            })?;
            if let Some(b) = parse_byte_token(piece) {
                raw_bytes.push(b);
            } else if self.uses_sp_space {
                raw_bytes.extend_from_slice(piece.replace('▁', " ").as_bytes());
            } else {
                raw_bytes.extend_from_slice(piece.as_bytes());
            }
        }
        Ok(String::from(String::from_utf8_lossy(&raw_bytes).as_ref()))
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::GGUF_MAGIC;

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
}
