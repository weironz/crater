//! Pure-Rust line-level unified diff generator for `plan --diff` previews.

/// Generate a compact unified diff between `old` and `new` with `context` lines
/// of surrounding context. Returns an empty string if the texts are identical.
pub fn unified_diff(
    from_label: &str,
    to_label: &str,
    old: &str,
    new: &str,
    context: usize,
) -> String {
    if old == new {
        return String::new();
    }
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();

    // Trim common prefix and suffix to keep the DP window tiny on large configs.
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (a.len() - prefix)
        && suffix < (b.len() - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];

    #[derive(Clone, Copy)]
    enum Op {
        Eq(usize, usize),
        Del(usize),
        Ins(usize),
    }

    let mut ops = Vec::with_capacity(a.len().max(b.len()));
    for i in 0..prefix {
        ops.push(Op::Eq(i, i));
    }

    // Fallback to whole-middle replace if the changed region is very large.
    if a_mid.len().saturating_mul(b_mid.len()) > 250_000 {
        for i in 0..a_mid.len() {
            ops.push(Op::Del(prefix + i));
        }
        for j in 0..b_mid.len() {
            ops.push(Op::Ins(prefix + j));
        }
    } else {
        let (m, n) = (a_mid.len(), b_mid.len());
        let mut dp = vec![vec![0usize; n + 1]; m + 1];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i][j] = if a_mid[i] == b_mid[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if a_mid[i] == b_mid[j] {
                ops.push(Op::Eq(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                ops.push(Op::Del(prefix + i));
                i += 1;
            } else {
                ops.push(Op::Ins(prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push(Op::Del(prefix + i));
            i += 1;
        }
        while j < n {
            ops.push(Op::Ins(prefix + j));
            j += 1;
        }
    }

    for k in 0..suffix {
        ops.push(Op::Eq(a.len() - suffix + k, b.len() - suffix + k));
    }

    // Group changed ops into hunks separated by > 2*context equal lines.
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            Op::Eq(_, _) => None,
            Op::Del(_) | Op::Ins(_) => Some(idx),
        })
        .collect();
    if changed_indices.is_empty() {
        return String::new();
    }

    let mut out = format!("--- {from_label}\n+++ {to_label}\n");
    let mut h_idx = 0usize;
    while h_idx < changed_indices.len() {
        let start = changed_indices[h_idx].saturating_sub(context);
        let mut end = (changed_indices[h_idx] + context + 1).min(ops.len());
        h_idx += 1;
        while h_idx < changed_indices.len() {
            let next_start = changed_indices[h_idx].saturating_sub(context);
            if next_start <= end {
                end = (changed_indices[h_idx] + context + 1).min(ops.len());
                h_idx += 1;
            } else {
                break;
            }
        }

        let hunk = &ops[start..end];
        let old_start = hunk
            .iter()
            .find_map(|op| match *op {
                Op::Eq(i, _) | Op::Del(i) => Some(i + 1),
                Op::Ins(_) => None,
            })
            .unwrap_or(1);
        let new_start = hunk
            .iter()
            .find_map(|op| match *op {
                Op::Eq(_, j) | Op::Ins(j) => Some(j + 1),
                Op::Del(_) => None,
            })
            .unwrap_or(1);
        let old_count = hunk
            .iter()
            .filter(|op| matches!(op, Op::Eq(_, _) | Op::Del(_)))
            .count();
        let new_count = hunk
            .iter()
            .filter(|op| matches!(op, Op::Eq(_, _) | Op::Ins(_)))
            .count();

        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in hunk {
            match *op {
                Op::Eq(i, _) => {
                    out.push(' ');
                    out.push_str(a[i]);
                    out.push('\n');
                }
                Op::Del(i) => {
                    out.push('-');
                    out.push_str(a[i]);
                    out.push('\n');
                }
                Op::Ins(j) => {
                    out.push('+');
                    out.push_str(b[j]);
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_produce_empty_diff() {
        assert_eq!(unified_diff("a", "b", "x\ny\n", "x\ny\n", 2), "");
    }

    #[test]
    fn renders_compact_unified_diff_hunk() {
        let old = "line1\nline2\nold\nline4\nline5\n";
        let new = "line1\nline2\nnew\nline4\nline5\n";
        let d = unified_diff("remote", "desired", old, new, 1);
        assert!(d.contains("--- remote\n+++ desired\n"), "{d}");
        assert!(d.contains("@@ -2,3 +2,3 @@\n"), "{d}");
        assert!(d.contains(" line2\n-old\n+new\n line4\n"), "{d}");
        assert!(!d.contains("line1"), "context trimmed: {d}");
    }
}
