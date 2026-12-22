//! Record ids that sort by time. Port of `gateway/dump/src/ulid.ts` and the
//! monotonic factory of the `ulid` package.
//! <https://github.com/ulid/spec>

use std::sync::Mutex;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RANDOM_BITS: u32 = 80;

struct Last {
    timestamp: i64,
    random: u128,
}

static LAST: Mutex<Last> = Mutex::new(Last {
    timestamp: -1,
    random: 0,
});

/// An id for `now`, in milliseconds since the Unix epoch. Ids of one process
/// always increase: within one millisecond, or when the clock goes back, the
/// last id counts up.
pub fn ulid(now: i64) -> String {
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if now > last.timestamp {
        last.timestamp = now;
        last.random = rand::random::<u128>() >> (u128::BITS - RANDOM_BITS);
    } else {
        last.random += 1;
        assert!(last.random >> RANDOM_BITS == 0, "cannot increment this string");
    }
    encode(last.timestamp, last.random)
}

fn encode(timestamp: i64, random: u128) -> String {
    let timestamp = u128::try_from(timestamp).expect("a time after 1970");
    let value = (timestamp << RANDOM_BITS) | random;
    (0..26)
        .rev()
        .map(|digit| char::from(ALPHABET[(value >> (digit * 5)) as usize & 31]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_the_specification() {
        // https://github.com/ulid/spec#canonical-string-representation
        assert_eq!(&encode(1_469_918_176_385, 0)[..10], "01ARYZ6S41");
        assert_eq!(encode((1 << 48) - 1, (1 << 80) - 1), "7ZZZZZZZZZZZZZZZZZZZZZZZZZ");
        assert_eq!(encode(0, 33), "00000000000000000000000011");
    }

    #[test]
    fn increases_within_a_millisecond_and_when_the_clock_goes_back() {
        let now = 4_000_000_000_000;
        let ids = [now, now, now - 1_000, now + 3, now - 2_000].map(ulid);
        assert!(ids.is_sorted_by(|a, b| a < b), "{ids:?}");
        assert_eq!(ids[0][..10], ids[2][..10]);
        assert_eq!(ids[3][..10], ids[4][..10]);
    }
}
