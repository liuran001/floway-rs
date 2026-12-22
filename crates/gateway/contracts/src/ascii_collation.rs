//! The order of the English collation among printable ASCII texts without the
//! collator, which costs a hundred times as much. V8 takes the same way.
//! <https://github.com/v8/v8/blob/main/src/objects/intl-objects.cc> (`TryFastCompareStrings`)

use std::cmp::Ordering;

use icu_collator::CollatorBorrowed;

/// The primary weight of every printable character; 0 for the others.
pub(crate) struct AsciiCollation([u8; 128]);

impl AsciiCollation {
    /// Learns the order of the characters from the collator.
    pub fn of(collator: &CollatorBorrowed<'_>) -> Self {
        let text = |byte: &u8| (*byte as char).to_string();
        let mut order: Vec<u8> = (b' '..=b'~').filter(|byte| !byte.is_ascii_uppercase()).collect();
        order.sort_by(|left, right| collator.compare(&text(left), &text(right)));
        let mut weights = [0; 128];
        for (at, byte) in order.iter().enumerate() {
            weights[usize::from(*byte)] = at as u8 + 1;
            weights[usize::from(byte.to_ascii_uppercase())] = at as u8 + 1;
        }
        Self(weights)
    }

    fn weight(&self, byte: u8) -> Option<u8> {
        self.0.get(usize::from(byte)).copied().filter(|weight| *weight > 0)
    }

    /// `None` when one of them is not printable ASCII. With `is_numeric`, runs
    /// of digits compare as the numbers they spell.
    pub fn compare(&self, left: &str, right: &str, is_numeric: bool) -> Option<Ordering> {
        let (left, right) = (left.as_bytes(), right.as_bytes());
        let (mut at, mut other_at) = (0, 0);
        // Lower case comes first where nothing else differs.
        let mut by_case = Ordering::Equal;
        let mut order = Ordering::Equal;
        while order.is_eq() {
            let (&byte, &other) = match (left.get(at), right.get(other_at)) {
                (Some(byte), Some(other)) => (byte, other),
                (None, None) => return Some(by_case),
                (rest, other_rest) => {
                    order = rest.is_some().cmp(&other_rest.is_some());
                    break;
                }
            };
            if is_numeric && byte.is_ascii_digit() && other.is_ascii_digit() {
                let (number, other_number) = (number(&left[at..]), number(&right[other_at..]));
                at += number.length;
                other_at += other_number.length;
                order = (number.digits.len(), number.digits).cmp(&(other_number.digits.len(), other_number.digits));
                continue;
            }
            order = self.weight(byte)?.cmp(&self.weight(other)?);
            if byte != other && by_case.is_eq() {
                by_case = other.cmp(&byte);
            }
            at += 1;
            other_at += 1;
        }
        // A combining character further on would belong to what was compared.
        let is_printable = |rest: &[u8]| rest.iter().all(|byte| self.weight(*byte).is_some());
        (is_printable(&left[at..]) && is_printable(&right[other_at..])).then_some(order)
    }
}

struct Number<'t> {
    /// Without leading zeros.
    digits: &'t [u8],
    length: usize,
}

fn number(text: &[u8]) -> Number<'_> {
    let length = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let zeros = text[..length].iter().take_while(|byte| **byte == b'0').count();
    Number {
        digits: &text[zeros..length],
        length,
    }
}
