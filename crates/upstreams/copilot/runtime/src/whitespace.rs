//! Notices tool calls that will never end. Port of
//! `upstreams/copilot/runtime/src/pipelines/chat/common/lib/whitespace-overflow.ts`.
//!
//! Models of Copilot have been seen to write nothing but line breaks and tabs
//! into the arguments of a function until they ran out of tokens, which leaves
//! a client waiting for JSON that never comes.
//!
//! - <https://github.com/caozhiyuan/copilot-api/commit/4c0d775e1dc6b8648c7ad5f21fb783fc3246facf>
//! - <https://github.com/caozhiyuan/copilot-api/commit/3cdc32c0811469da9eebec5ca3892caf068df542>

const MAX_CONSECUTIVE: usize = 20;

/// The line breaks and tabs since the last character that is no whitespace.
/// Spaces neither count nor end them.
#[derive(Debug, Default)]
pub struct WhitespaceRun(usize);

impl WhitespaceRun {
    /// `checkWhitespaceOverflow`: whether there are too many, with `text`.
    pub fn overflows(&mut self, text: &str) -> bool {
        for byte in text.bytes() {
            match byte {
                b' ' => {}
                b'\r' | b'\n' | b'\t' => self.0 += 1,
                _ => self.0 = 0,
            }
            if self.0 > MAX_CONSECUTIVE {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_across_pieces() {
        let mut run = WhitespaceRun::default();
        assert!(!run.overflows(&"\n ".repeat(20)));
        assert!(!run.overflows("   "));
        assert!(run.overflows("\t"));
        let mut run = WhitespaceRun::default();
        assert!(!run.overflows(&"\n".repeat(20)));
        assert!(!run.overflows("x\n"));
        assert!(!run.overflows(&"\r".repeat(19)));
        assert!(run.overflows("\n"));
    }
}
