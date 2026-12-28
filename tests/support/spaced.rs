//! A secret that holds spaces, in texts that are cut. A cut between two words is a cut inside this secret.

pub const SPACED_SECRET: &str = "correct horse battery staple";

/// Texts of many words with the secret at each position across the cut, whatever stands before the text.
pub fn around_the_cut(limit: usize) -> Vec<String> {
    (limit - 90..=limit + 5)
        .map(|before| {
            let words = "z ".repeat(before / 2);
            let words = if before % 2 == 1 { words + " " } else { words };
            format!("{words}{SPACED_SECRET} and more")
        })
        .collect()
}

/// No piece of the secret either.
pub fn assert_no_part(shown: &str) {
    for part in SPACED_SECRET.as_bytes().windows(5) {
        let part = std::str::from_utf8(part).unwrap();
        assert!(!shown.contains(part), "\"{part}\" is in: {shown}");
    }
}
