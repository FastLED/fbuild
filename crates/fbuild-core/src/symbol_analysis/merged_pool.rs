//! A `SHF_MERGE` string/constant pool: `ld` folds every mergeable input
//! section of an output section into the first contributor and prints the
//! pool's size on that one row (FastLED/fbuild#2651). The row therefore
//! carries bytes the function in its section name never contributed, so it
//! is apportioned across the objects that did.

/// One contributor of a linker-merged string/constant pool.
#[derive(Debug, Clone)]
pub struct MergedContribution {
    /// Where the contributor's bytes start: the pool row's own address for
    /// the first contributor, else the frontier `ld` folded it in at.
    pub addr: u64,
    /// The contributor's real size, from `(size before relaxing)`.
    pub size: u64,
    pub archive: Option<String>,
    pub object: String,
}

/// A `SHF_MERGE` pool: one map row carries every contributor's bytes.
/// `ld` prints the folded rows at size 0 with their real size on a
/// `(size before relaxing)` line, so the row's size is the size of the
/// whole pool, not the bytes of the function named in its section name.
#[derive(Debug, Clone)]
pub struct MergedPool {
    /// Contributors in map order; the first entry is the row itself.
    pub contributions: Vec<MergedContribution>,
}

impl MergedPool {
    /// Split `total` bytes across the contributors in proportion to their
    /// real sizes, largest remainder first, so the shares sum to `total`
    /// exactly. The remainder (linker alignment padding) never inflates a
    /// contributor by more than one byte.
    pub fn apportion(&self, total: u64) -> Vec<u64> {
        let weights: Vec<u64> = self.contributions.iter().map(|c| c.size).collect();
        let sum: u64 = weights.iter().sum();
        if weights.is_empty() {
            return Vec::new();
        }
        if sum == 0 {
            let mut shares = vec![0u64; weights.len()];
            shares[0] = total;
            return shares;
        }
        let mut shares = Vec::with_capacity(weights.len());
        let mut remainders = Vec::with_capacity(weights.len());
        let mut assigned = 0u64;
        for (idx, weight) in weights.iter().enumerate() {
            let scaled = u128::from(total) * u128::from(*weight);
            let share = (scaled / u128::from(sum)) as u64;
            assigned += share;
            shares.push(share);
            remainders.push((scaled % u128::from(sum), idx));
        }
        let mut leftover = total.saturating_sub(assigned);
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, idx) in remainders {
            if leftover == 0 {
                break;
            }
            shares[idx] += 1;
            leftover -= 1;
        }
        shares
    }
}

/// Name of a row apportioned out of a linker-merged string pool.
/// Deliberately not the function whose section name `ld` kept, so no
/// function owner is implied for bytes it did not contribute
/// (FastLED/fbuild#2651).
pub fn merged_pool_row_name(output_section: &str) -> String {
    format!("[merged strings] {output_section}")
}
