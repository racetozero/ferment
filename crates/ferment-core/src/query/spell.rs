//! A port of Ruby's `DidYouMean::SpellChecker`, which brew uses for the
//! "Did you mean ...?" suffix of unknown-name errors and for the extra
//! suggestions at the end of `brew search` results.

fn normalize(word: &str) -> Vec<char> {
    word.to_lowercase()
        .chars()
        .filter(|ch| *ch != '@')
        .collect()
}

/// Whether `word` shares too few characters with `wanted` to come near
/// `threshold`, whatever their order. `letters` has a bit for each character
/// of `wanted`, which is ASCII. This refuses most of a dictionary without
/// normalizing it.
fn too_different(word: &str, wanted: &[char], letters: u128, threshold: f64) -> bool {
    if !word.is_ascii() {
        return false;
    }
    let (mut length, mut shared) = (0, 0);
    for byte in word.bytes().filter(|byte| *byte != b'@') {
        length += 1;
        shared += usize::from(letters >> byte.to_ascii_lowercase() & 1 == 1);
    }
    if length == 0 || shared == 0 {
        return threshold > 0.0;
    }
    let matches = shared.min(wanted.len()) as f64;
    let jaro = (matches / length as f64 + matches / wanted.len() as f64 + 1.0) / 3.0;
    // The largest prefix bonus, and room for rounding.
    jaro + 0.4 * (1.0 - jaro) + 1e-9 < threshold
}

fn jaro(a: &[char], b: &[char]) -> f64 {
    let (short, long) = if a.len() > b.len() { (b, a) } else { (a, b) };
    let range = if long.len() > 3 {
        long.len() / 2 - 1
    } else {
        0
    };
    let mut short_flags = vec![false; short.len()];
    let mut long_flags = vec![false; long.len()];
    let mut matches = 0.0;
    for (i, ch) in short.iter().enumerate() {
        let start = i.saturating_sub(range);
        let last = i + range;
        let mut j = start;
        while j <= last && j < long.len() {
            if !long_flags[j] && *ch == long[j] {
                long_flags[j] = true;
                short_flags[i] = true;
                matches += 1.0;
                break;
            }
            j += 1;
        }
    }
    let mut transpositions = 0.0;
    let mut k = 0;
    for (i, ch) in short.iter().enumerate() {
        if !short_flags[i] {
            continue;
        }
        let mut index = k;
        let mut j = k;
        while j < long.len() {
            index = j;
            if long_flags[j] {
                k = j + 1;
                break;
            }
            j += 1;
        }
        if *ch != long[index] {
            transpositions += 1.0;
        }
    }
    let transpositions = (transpositions / 2.0f64).floor();
    if matches == 0.0 {
        return 0.0;
    }
    (matches / short.len() as f64
        + matches / long.len() as f64
        + (matches - transpositions) / matches)
        / 3.0
}

/// Jaro-Winkler similarity with Ruby's prefix bonus (at most 4 characters,
/// weight 0.1, applied above 0.7).
fn jaro_winkler(a: &[char], b: &[char]) -> f64 {
    let distance = jaro(a, b);
    if distance <= 0.7 {
        return distance;
    }
    let prefix = a.iter().zip(b).take(4).take_while(|(x, y)| x == y).count();
    distance + prefix as f64 * 0.1 * (1.0 - distance)
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous + usize::from(ca != cb);
            previous = row[j + 1];
            row[j + 1] = (row[j + 1] + 1).min(row[j] + 1).min(substitution);
        }
    }
    row[b.len()]
}

/// The words of `dictionary` that look like `input`, best match first, with
/// the same thresholds as `DidYouMean::SpellChecker#correct`. A word that
/// the dictionary repeats counts once, at its first place.
pub fn correct<'a>(dictionary: impl IntoIterator<Item = &'a str>, input: &str) -> Vec<&'a str> {
    let wanted = normalize(input);
    let threshold = if wanted.len() > 3 { 0.834 } else { 0.77 };
    let letters = wanted
        .iter()
        .try_fold(0u128, |bits, ch| {
            ch.is_ascii().then(|| bits | 1 << u32::from(*ch))
        })
        .filter(|_| !wanted.is_empty());
    let mut seen = std::collections::HashSet::new();
    let mut words: Vec<(f64, &str, Vec<char>)> = dictionary
        .into_iter()
        .filter(|word| *word != input)
        .filter(|word| {
            letters.is_none_or(|letters| !too_different(word, &wanted, letters, threshold))
        })
        .filter_map(|word| {
            let normalized = normalize(word);
            (jaro_winkler(&normalized, &wanted) >= threshold && seen.insert(word)).then(|| {
                // Ruby sorts by the distance of the word as written.
                let raw: Vec<char> = word.chars().collect();
                (jaro_winkler(&raw, &wanted), word, normalized)
            })
        })
        .collect();
    // `sort_by` then `reverse!`: ties end up in reverse dictionary order.
    words.sort_by(|a, b| a.0.total_cmp(&b.0));
    words.reverse();
    let limit = (wanted.len() as f64 * 0.25).ceil() as usize;
    let corrections: Vec<&str> = words
        .iter()
        .filter(|(_, _, normalized)| levenshtein(normalized, &wanted) <= limit)
        .map(|(_, word, _)| *word)
        .collect();
    if !corrections.is_empty() {
        return corrections;
    }
    words
        .iter()
        .filter(|(_, _, normalized)| {
            levenshtein(normalized, &wanted) < wanted.len().min(normalized.len())
        })
        .map(|(_, word, _)| *word)
        .take(1)
        .collect()
}

/// `a`, `a or b`, `a, b or c` (Ruby's `to_sentence` with `conjunction: "or"`).
pub fn to_sentence(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_like_did_you_mean() {
        let dictionary = ["fio", "fop", "fox", "wget", "notmuch", "ouch", "nosuchx"];
        assert_eq!(correct(dictionary, "foo"), ["fox", "fop", "fio"]);
        assert!(correct(dictionary, "nosuch").contains(&"ouch"));
        assert_eq!(to_sentence(&["a", "b", "c"]), "a, b or c");
    }

    #[test]
    fn the_quick_refusal_never_refuses_a_close_word() {
        let mut state = 7u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % below
        };
        for _ in 0..200_000 {
            let mut word = || -> String {
                (0..random(9))
                    .map(|_| char::from(b"abcD@-1"[random(7)]))
                    .collect()
            };
            let (word, wanted) = (word(), normalize(&word()));
            let letters = wanted
                .iter()
                .fold(0u128, |bits, ch| bits | 1 << u32::from(*ch));
            for threshold in [0.77, 0.834] {
                if !wanted.is_empty() && too_different(&word, &wanted, letters, threshold) {
                    let score = jaro_winkler(&normalize(&word), &wanted);
                    assert!(score < threshold, "{word} {wanted:?} {score}");
                }
            }
        }
    }

    #[test]
    fn levenshtein_counts_edits() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(levenshtein(&chars("kitten"), &chars("sitting")), 3);
        assert_eq!(levenshtein(&chars(""), &chars("abc")), 3);
    }
}
