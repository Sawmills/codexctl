//! Fuzzy alias suggestion ("did you mean...?") for typos and partial matches.

/// Return up to 3 closest candidate aliases for `query` (prefix, substring, or
/// Damerau-Levenshtein edit distance scaled by length up to 3).
pub fn suggest_aliases<'a>(
    query: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<(u8, usize, String)> = Vec::new();
    for candidate in candidates {
        let lower = candidate.to_ascii_lowercase();
        if lower == needle {
            continue;
        }
        let rank = if lower.starts_with(&needle) {
            Some((0u8, lower.len().saturating_sub(needle.len())))
        } else if lower.contains(&needle) || needle.contains(&lower) {
            Some((1u8, lower.len().abs_diff(needle.len())))
        } else {
            let dist = damerau_levenshtein(&needle, &lower);
            let max_dist = (needle.len().max(lower.len()) / 3).clamp(1, 3);
            (dist <= max_dist).then_some((2u8, dist))
        };
        if let Some((tier, score)) = rank {
            ranked.push((tier, score, candidate.to_owned()));
        }
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    ranked.dedup_by(|a, b| a.2.eq_ignore_ascii_case(&b.2));
    ranked.into_iter().take(3).map(|(_, _, s)| s).collect()
}

/// Format `; did you mean: a, b, c?` or an empty string when no close match exists.
pub fn did_you_mean<'a>(query: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    let suggestions = suggest_aliases(query, candidates);
    if suggestions.is_empty() {
        String::new()
    } else {
        format!("; did you mean: {}?", suggestions.join(", "))
    }
}

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut d = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in d.iter_mut().enumerate().take(m + 1) {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate().take(n + 1) {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[m][n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_prefix_substring_and_typos_up_to_three() {
        let accounts = [
            "erez+1@sawmills.ai",
            "amir+p3@sawmills.ai",
            "amir+p2@sawmills.ai",
            "amir@sawmills.ai",
            "amir+p4@sawmills.ai",
        ];
        assert_eq!(
            suggest_aliases("amir", accounts),
            vec![
                "amir@sawmills.ai",
                "amir+p2@sawmills.ai",
                "amir+p3@sawmills.ai",
            ]
        );
        assert_eq!(
            suggest_aliases("wrok", ["work", "personal", "backup"]),
            vec!["work"]
        );
        assert!(suggest_aliases("zzzzzzzzzz", ["work", "personal"]).is_empty());
    }
}
