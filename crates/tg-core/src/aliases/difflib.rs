//!
//! Only `SequenceMatcher(None, a, b).ratio()` over characters is needed. The matching-block
//! popular characters from the index when `b` has 200 or more elements, because that heuristic
//! changes the result for long strings.

use hashbrown::HashMap;

#[must_use]
pub fn ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    let matches = Matcher::new(&a, &b).matching_characters();
    #[allow(clippy::cast_precision_loss)]
    let value = 2.0 * matches as f64 / total as f64;
    value
}

struct Matcher<'a> {
    a: &'a [char],
    b: &'a [char],
    /// Positions of each character in `b`, without the popular ones.
    b2j: HashMap<char, Vec<usize>>,
}

impl<'a> Matcher<'a> {
    fn new(a: &'a [char], b: &'a [char]) -> Self {
        let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
        for (i, &c) in b.iter().enumerate() {
            b2j.entry(c).or_default().push(i);
        }
        let n = b.len();
        if n >= 200 {
            let ntest = n / 100 + 1;
            b2j.retain(|_, idxs| idxs.len() <= ntest);
        }
        Self { a, b, b2j }
    }

    fn a_at(&self, i: usize) -> Option<char> {
        self.a.get(i).copied()
    }

    fn b_at(&self, j: usize) -> Option<char> {
        self.b.get(j).copied()
    }

    /// `find_longest_match(alo, ahi, blo, bhi)` returning `(i, j, size)`.
    fn find_longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut best_i, mut best_j, mut best_size) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            if let Some(indices) = self.a_at(i).and_then(|c| self.b2j.get(&c)) {
                for &j in indices {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let prev = j
                        .checked_sub(1)
                        .and_then(|p| j2len.get(&p))
                        .copied()
                        .unwrap_or(0);
                    let k = prev + 1;
                    newj2len.insert(j, k);
                    if k > best_size {
                        best_i = i + 1 - k;
                        best_j = j + 1 - k;
                        best_size = k;
                    }
                }
            }
            j2len = newj2len;
        }
        // Extend over elements the index left out (the popular ones). Without an `isjunk`
        // runs and is omitted.
        while best_i > alo
            && best_j > blo
            && self.a_at(best_i - 1).is_some()
            && self.a_at(best_i - 1) == self.b_at(best_j - 1)
        {
            best_i -= 1;
            best_j -= 1;
            best_size += 1;
        }
        while best_i + best_size < ahi
            && best_j + best_size < bhi
            && self.a_at(best_i + best_size).is_some()
            && self.a_at(best_i + best_size) == self.b_at(best_j + best_size)
        {
            best_size += 1;
        }
        (best_i, best_j, best_size)
    }

    /// Sum of the sizes of `get_matching_blocks()`.
    fn matching_characters(&self) -> usize {
        let mut total = 0;
        let mut queue = vec![(0, self.a.len(), 0, self.b.len())];
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k == 0 {
                continue;
            }
            total += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_cases() {
        assert!((ratio("", "") - 1.0).abs() < f64::EPSILON);
        assert!((ratio("abc", "") - 0.0).abs() < f64::EPSILON);
        assert!((ratio("abcd", "bcde") - 0.75).abs() < f64::EPSILON);
        assert!((ratio("андрей", "андрею") - 10.0 / 12.0).abs() < 1e-12);
    }

    #[test]
    fn autojunk_changes_long_inputs() {
        // With 200+ characters of `b`, characters seen more than n/100+1 times leave the
        // index and only count when adjacent to a real match.
        let a = "a".repeat(10);
        let b = "a".repeat(200);
        assert!((ratio(&a, &b) - 20.0 / 210.0).abs() < 1e-12);
        let b = format!("x{}", "a".repeat(199));
        assert!((ratio(&a, &b)).abs() < f64::EPSILON);
    }
}
