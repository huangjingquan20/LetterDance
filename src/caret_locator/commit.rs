use super::*;
/// 滑动窗口版字符级 Diff（默认冷启动防重放语义封装，供测试直接调用）。
///
/// 返回 `curr` 中所有属于本次新增部分的字符索引列表（按升序排列，最多截取最后 `max_stagger` 个）。
#[cfg(test)]
pub fn diff_tail_chars(prev: &[char], curr: &[char], max_stagger: usize) -> Vec<usize> {
    diff_tail_chars_with_baseline(prev, curr, false, false, max_stagger)
}

/// 「上一次读到空文本」只有在本次确实可能一次插入多字时才可信：
/// 同一窗口内切到已有内容的输入框后只敲一个普通键，绝不能把框内已有文字当成新增整段重放。
pub(super) fn known_empty_for_diff(
    prev_known_empty: bool,
    is_multi_commit: bool,
    has_anchor: bool,
    curr_len: usize,
    single_key_budget: usize,
) -> bool {
    prev_known_empty && (is_multi_commit || has_anchor || curr_len <= single_key_budget)
}

/// 策略 A 的新增字符索引：保留完整尾部窗口（不截断到 13），
/// 让调用方先过滤空白再判断是否超过 `MAX_BULK_INSERT_CHARS`。
pub(super) fn observed_insertions(
    prev_tail: &[char],
    curr_tail: &[char],
    prev_known_empty: bool,
    allow_disjoint_commit: bool,
    is_multi_commit: bool,
    has_anchor: bool,
    single_key_budget: usize,
) -> Vec<usize> {
    let known_empty = known_empty_for_diff(
        prev_known_empty,
        is_multi_commit,
        has_anchor,
        curr_tail.len(),
        single_key_budget,
    );
    diff_tail_chars_with_baseline(
        prev_tail,
        curr_tail,
        known_empty,
        allow_disjoint_commit,
        curr_tail.len(),
    )
}

/// 带已知基线语义的滑动窗口字符级 Diff：
/// - `prev_known_empty`: 明确观测到前一状态为空输入框时，一次提交整词应完整返回全部新字符；
/// - `allow_disjoint_commit`: 本次确为不超过词组上限的中文整词提交时，即使切换聊天或带占位符也可完整返回新词。
pub(crate) fn diff_tail_chars_with_baseline(
    prev: &[char],
    curr: &[char],
    prev_known_empty: bool,
    allow_disjoint_commit: bool,
    max_stagger: usize,
) -> Vec<usize> {
    if curr.is_empty() || max_stagger == 0 || prev == curr {
        return Vec::new();
    }

    if prev.is_empty() {
        let mut indices = if prev_known_empty || allow_disjoint_commit {
            (0..curr.len()).collect::<Vec<_>>()
        } else {
            let start = curr.len().saturating_sub(1);
            (start..curr.len()).collect::<Vec<_>>()
        };
        if indices.len() > max_stagger {
            let drop_n = indices.len() - max_stagger;
            indices.drain(0..drop_n);
        }
        return indices;
    }

    // 候选方案 1：标准前后缀精确 Diff
    let mut prefix = 0;
    while prefix < prev.len() && prefix < curr.len() && prev[prefix] == curr[prefix] {
        prefix += 1;
    }
    // 纯尾删：没有任何新增字；继续做滑窗对齐会在重复文本里误选旧字。
    if prefix == curr.len() {
        return Vec::new();
    }
    // 纯尾部追加：新增字就是前缀之后的部分。
    if prefix == prev.len() {
        return (prefix.max(curr.len().saturating_sub(max_stagger))..curr.len()).collect();
    }
    let mut prev_end = prev.len();
    let mut curr_end = curr.len();
    while prev_end > prefix && curr_end > prefix && prev[prev_end - 1] == curr[curr_end - 1] {
        prev_end -= 1;
        curr_end -= 1;
    }
    // 只删除了中段/开头字符（保留下来的都来自 prev），没有新增字。
    if curr_end == prefix {
        return Vec::new();
    }
    // 回车或 Shift 切换中英文直接上屏拼音字母时，输入法会去掉分词撇号（ni'hao -> nihao）：
    // - 若仅去掉撇号无新增字符（Enter 上屏）：返回空（字母早已上浮过）；
    // - 若按 Shift 上屏后紧接着敲入了新英文字母（ni'hao -> nihaod）：仅提取真正新增的后缀（'d'）。
    if prev[prefix..prev_end].contains(&'\'') {
        let stripped_prev: Vec<char> = prev[prefix..prev_end]
            .iter()
            .copied()
            .filter(|&c| c != '\'')
            .collect();
        let curr_mid = &curr[prefix..curr_end];
        if !stripped_prev.is_empty() && curr_mid.starts_with(&stripped_prev) {
            let added_start = prefix + stripped_prev.len();
            let clamp_start = added_start.max(curr_end.saturating_sub(max_stagger));
            return (clamp_start..curr_end).collect();
        }
    }
    let candidate_std: Option<Vec<usize>> = if curr_end > prefix {
        Some((prefix..curr_end).collect())
    } else {
        None
    };

    // 候选方案 2：双向滑动窗口平移对齐（覆盖窗口左移 p_pos > 0，以及拼音缩窄为汉字引起的窗口右移 c_pos > 0）
    let mut best_shift: Option<(usize, Vec<usize>)> = None;

    // 2a. 窗口左移（prev[p_pos..] 与 curr[0..] 的公共前缀）
    for p_pos in 1..prev.len() {
        let max_k = (prev.len() - p_pos).min(curr.len());
        if max_k < 2 {
            break;
        }
        let mut k = 0;
        while k < max_k && prev[p_pos + k] == curr[k] {
            k += 1;
        }
        if k >= 2 && k < curr.len() {
            let cand = (k..curr.len()).collect::<Vec<_>>();
            let replace = match &best_shift {
                None => true,
                Some((bk, bc)) => k > *bk || (k == *bk && cand.len() < bc.len()),
            };
            if replace {
                best_shift = Some((k, cand));
            }
        }
    }

    // 2b. 窗口右移（prev[0..] 与 curr[c_pos..] 的公共前缀，如满 40 字时 wo'men -> 我们 多露出左侧旧字）
    for c_pos in 1..curr.len() {
        let max_k = prev.len().min(curr.len() - c_pos);
        if max_k < 2 {
            break;
        }
        let mut k = 0;
        while k < max_k && prev[k] == curr[c_pos + k] {
            k += 1;
        }
        if k >= 2 && c_pos + k < curr.len() {
            let cand = ((c_pos + k)..curr.len()).collect::<Vec<_>>();
            let replace = match &best_shift {
                None => true,
                Some((bk, bc)) => k > *bk || (k == *bk && cand.len() < bc.len()),
            };
            if replace {
                best_shift = Some((k, cand));
            }
        }
    }

    let mut indices = match (candidate_std, best_shift) {
        (Some(std_idx), Some((shift_k, shift_idx))) => {
            if shift_k > prefix || (shift_k == prefix && shift_idx.len() < std_idx.len()) {
                shift_idx
            } else if prefix == 0 {
                let prev_all_pinyin_or_ws =
                    prev.iter().all(|c| is_pinyin_char(*c) || c.is_whitespace());
                if prev_all_pinyin_or_ws {
                    std_idx
                } else {
                    shift_idx
                }
            } else {
                std_idx
            }
        }
        (None, Some((_, shift_idx))) => shift_idx,
        (Some(std_idx), None) => {
            if prefix == 0 {
                let prev_all_pinyin_or_ws =
                    prev.iter().all(|c| is_pinyin_char(*c) || c.is_whitespace());
                if prev_all_pinyin_or_ws || allow_disjoint_commit {
                    std_idx
                } else {
                    // 跨段落/占位符切换导致前后完全不相交，绝不重放整段旧汉字，最多取末尾 1 字
                    let start = curr.len().saturating_sub(1);
                    (start..curr.len()).collect()
                }
            } else {
                std_idx
            }
        }
        (None, None) => return Vec::new(),
    };

    if indices.len() > max_stagger {
        let drop_n = indices.len() - max_stagger;
        indices.drain(0..drop_n);
    }
    indices
}
