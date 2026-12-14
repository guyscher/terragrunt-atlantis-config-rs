//! Go's `sort.Slice`, step for step.
//!
//! The original sorts its projects with it, and it is not a stable sort:
//! where two projects share a directory (a stack and a module, or two
//! stacks), their order in the output is whatever this algorithm leaves
//! behind. It is deterministic for a given input order, so the port sorts
//! the same way. A port of `sort/zsortfunc.go` (pattern-defeating
//! quicksort), which has not changed since Go 1.19.

/// Sorts `v` like `sort.Slice(v, less)`.
pub fn sort_slice<T>(v: &mut [T], less: impl Fn(&T, &T) -> bool) {
    let n = v.len();
    let limit = (usize::BITS - n.leading_zeros()) as usize;
    let mut data = Data { v, less: &less };
    data.pdqsort(0, n, limit);
}

#[derive(PartialEq, Clone, Copy)]
enum Hint {
    Unknown,
    Increasing,
    Decreasing,
}

struct Data<'a, T, F: Fn(&T, &T) -> bool> {
    v: &'a mut [T],
    less: &'a F,
}

impl<T, F: Fn(&T, &T) -> bool> Data<'_, T, F> {
    fn less(&self, i: usize, j: usize) -> bool {
        (self.less)(&self.v[i], &self.v[j])
    }

    fn swap(&mut self, i: usize, j: usize) {
        self.v.swap(i, j);
    }

    fn insertion_sort(&mut self, a: usize, b: usize) {
        for i in a + 1..b {
            let mut j = i;
            while j > a && self.less(j, j - 1) {
                self.swap(j, j - 1);
                j -= 1;
            }
        }
    }

    fn sift_down(&mut self, lo: usize, hi: usize, first: usize) {
        let mut root = lo;
        loop {
            let mut child = 2 * root + 1;
            if child >= hi {
                break;
            }
            if child + 1 < hi && self.less(first + child, first + child + 1) {
                child += 1;
            }
            if !self.less(first + root, first + child) {
                return;
            }
            self.swap(first + root, first + child);
            root = child;
        }
    }

    fn heap_sort(&mut self, a: usize, b: usize) {
        let first = a;
        let hi = b - a;
        for i in (0..=(hi - 1) / 2).rev() {
            self.sift_down(i, hi, first);
        }
        for i in (0..hi).rev() {
            self.swap(first, first + i);
            self.sift_down(0, i, first);
        }
    }

    fn pdqsort(&mut self, mut a: usize, mut b: usize, mut limit: usize) {
        const MAX_INSERTION: usize = 12;
        let mut was_balanced = true;
        let mut was_partitioned = true;
        loop {
            let length = b - a;
            if length <= MAX_INSERTION {
                self.insertion_sort(a, b);
                return;
            }
            // Too many bad pivots.
            if limit == 0 {
                self.heap_sort(a, b);
                return;
            }
            if !was_balanced {
                self.break_patterns(a, b);
                limit -= 1;
            }
            let (mut pivot, mut hint) = self.choose_pivot(a, b);
            if hint == Hint::Decreasing {
                self.reverse_range(a, b);
                pivot = (b - 1) - (pivot - a);
                hint = Hint::Increasing;
            }
            if was_balanced
                && was_partitioned
                && hint == Hint::Increasing
                && self.partial_insertion_sort(a, b)
            {
                return;
            }
            // Probably many equal elements: split off the ones equal to
            // the pivot.
            if a > 0 && !self.less(a - 1, pivot) {
                a = self.partition_equal(a, b, pivot);
                continue;
            }
            let (mid, already_partitioned) = self.partition(a, b, pivot);
            was_partitioned = already_partitioned;
            let (left_len, right_len) = (mid - a, b - mid);
            let balance_threshold = length / 8;
            if left_len < right_len {
                was_balanced = left_len >= balance_threshold;
                self.pdqsort(a, mid, limit);
                a = mid + 1;
            } else {
                was_balanced = right_len >= balance_threshold;
                self.pdqsort(mid + 1, b, limit);
                b = mid;
            }
        }
    }

    // `i` and `j` are signed in the original: `j` may step below `a`.
    fn partition(&mut self, a: usize, b: usize, pivot: usize) -> (usize, bool) {
        self.swap(a, pivot);
        let (mut i, mut j) = (a as isize + 1, b as isize - 1);
        let a_i = a;
        while i <= j && self.less(i as usize, a_i) {
            i += 1;
        }
        while i <= j && !self.less(j as usize, a_i) {
            j -= 1;
        }
        if i > j {
            self.swap(j as usize, a_i);
            return (j as usize, true);
        }
        self.swap(i as usize, j as usize);
        i += 1;
        j -= 1;
        loop {
            while i <= j && self.less(i as usize, a_i) {
                i += 1;
            }
            while i <= j && !self.less(j as usize, a_i) {
                j -= 1;
            }
            if i > j {
                break;
            }
            self.swap(i as usize, j as usize);
            i += 1;
            j -= 1;
        }
        self.swap(j as usize, a_i);
        (j as usize, false)
    }

    fn partition_equal(&mut self, a: usize, b: usize, pivot: usize) -> usize {
        self.swap(a, pivot);
        let (mut i, mut j) = (a as isize + 1, b as isize - 1);
        loop {
            while i <= j && !self.less(a, i as usize) {
                i += 1;
            }
            while i <= j && self.less(a, j as usize) {
                j -= 1;
            }
            if i > j {
                break;
            }
            self.swap(i as usize, j as usize);
            i += 1;
            j -= 1;
        }
        i as usize
    }

    fn partial_insertion_sort(&mut self, a: usize, b: usize) -> bool {
        const MAX_STEPS: usize = 5;
        const SHORTEST_SHIFTING: usize = 50;
        let mut i = a + 1;
        for _ in 0..MAX_STEPS {
            while i < b && !self.less(i, i - 1) {
                i += 1;
            }
            if i == b {
                return true;
            }
            if b - a < SHORTEST_SHIFTING {
                return false;
            }
            self.swap(i, i - 1);
            // The lower bound is 1, not `a + 1`, in the original too.
            if i - a >= 2 {
                let mut j = i - 1;
                while j >= 1 {
                    if !self.less(j, j - 1) {
                        break;
                    }
                    self.swap(j, j - 1);
                    j -= 1;
                }
            }
            if b - i >= 2 {
                let mut j = i + 1;
                while j < b {
                    if !self.less(j, j - 1) {
                        break;
                    }
                    self.swap(j, j - 1);
                    j += 1;
                }
            }
        }
        false
    }

    fn break_patterns(&mut self, a: usize, b: usize) {
        let length = b - a;
        if length >= 8 {
            let mut random = length as u64;
            let modulus = 1u64 << (usize::BITS - length.leading_zeros());
            let start = a + (length / 4) * 2 - 1;
            for idx in start..=start + 2 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let mut other = (random & (modulus - 1)) as usize;
                if other >= length {
                    other -= length;
                }
                self.swap(idx, a + other);
            }
        }
    }

    fn choose_pivot(&mut self, a: usize, b: usize) -> (usize, Hint) {
        const SHORTEST_NINTHER: usize = 50;
        const MAX_SWAPS: usize = 4 * 3;
        let l = b - a;
        let mut swaps = 0;
        let mut i = a + l / 4;
        let mut j = a + l / 4 * 2;
        let mut k = a + l / 4 * 3;
        if l >= 8 {
            if l >= SHORTEST_NINTHER {
                i = self.median(i - 1, i, i + 1, &mut swaps);
                j = self.median(j - 1, j, j + 1, &mut swaps);
                k = self.median(k - 1, k, k + 1, &mut swaps);
            }
            j = self.median(i, j, k, &mut swaps);
        }
        match swaps {
            0 => (j, Hint::Increasing),
            MAX_SWAPS => (j, Hint::Decreasing),
            _ => (j, Hint::Unknown),
        }
    }

    fn order2(&self, a: usize, b: usize, swaps: &mut usize) -> (usize, usize) {
        if self.less(b, a) {
            *swaps += 1;
            (b, a)
        } else {
            (a, b)
        }
    }

    fn median(&self, a: usize, b: usize, c: usize, swaps: &mut usize) -> usize {
        let (a, b) = self.order2(a, b, swaps);
        let (b, _c) = self.order2(b, c, swaps);
        let (_a, b) = self.order2(a, b, swaps);
        b
    }

    fn reverse_range(&mut self, a: usize, b: usize) {
        let (mut i, mut j) = (a, b - 1);
        while i < j {
            self.swap(i, j);
            i += 1;
            j -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sort_slice;

    /// The generator of the vectors below, so that they can be made again
    /// with the Go program in the comment on `matches_go_on_equal_keys`.
    fn keys(n: usize, modulus: u64, seed: u64) -> Vec<(u64, usize)> {
        let mut x = seed;
        (0..n)
            .map(|id| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % modulus, id)
            })
            .collect()
    }

    fn sorted_ids(n: usize, modulus: u64, seed: u64) -> Vec<usize> {
        let mut v = keys(n, modulus, seed);
        sort_slice(&mut v, |a, b| a.0 < b.0);
        assert!(v.windows(2).all(|w| w[0].0 <= w[1].0));
        v.into_iter().map(|(_, id)| id).collect()
    }

    #[test]
    fn sorts() {
        for n in [0, 1, 2, 12, 13, 49, 50, 51, 200, 1000] {
            for modulus in [1, 2, 7, 1 << 40] {
                let mut v = keys(n, modulus, 88172645463325252);
                let mut want = v.clone();
                want.sort();
                sort_slice(&mut v, |a, b| a < b);
                assert_eq!(v, want, "n={n} modulus={modulus}");
            }
        }
        let mut descending: Vec<usize> = (0..300).rev().collect();
        sort_slice(&mut descending, |a, b| a < b);
        assert!(descending.windows(2).all(|w| w[0] < w[1]));
    }

    #[rustfmt::skip]
    const VECTORS: &[(usize, u64, u64, &[usize])] = &[
        (13, 2, 88172645463325278, &[9, 1, 2, 3, 5, 0, 11, 4, 6, 7, 8, 10, 12]),
        (13, 3, 88172645463325291, &[9, 6, 0, 11, 12, 1, 2, 3, 4, 5, 7, 8, 10]),
        (13, 5, 88172645463325317, &[12, 10, 8, 7, 2, 0, 9, 3, 6, 5, 4, 11, 1]),
        (20, 2, 88172645463325292, &[8, 18, 2, 16, 4, 12, 11, 0, 10, 9, 7, 6, 5, 13, 14, 15, 3, 17, 1, 19]),
        (20, 3, 88172645463325312, &[10, 13, 19, 3, 17, 5, 6, 14, 12, 1, 9, 11, 7, 15, 4, 18, 2, 0, 8, 16]),
        (20, 5, 88172645463325352, &[14, 19, 17, 3, 4, 0, 15, 5, 11, 6, 2, 1, 16, 9, 10, 13, 8, 12, 7, 18]),
        (37, 2, 88172645463325326, &[27, 19, 36, 34, 30, 29, 21, 18, 1, 17, 10, 15, 12, 33, 7, 11, 16, 9, 8, 13, 5, 6, 22, 14, 23, 20, 24, 0, 28, 26, 4, 31, 32, 25, 3, 35, 2]),
        (37, 3, 88172645463325363, &[18, 13, 36, 35, 29, 28, 6, 27, 8, 9, 26, 24, 10, 31, 2, 3, 34, 17, 33, 30, 5, 20, 22, 7, 11, 25, 0, 23, 21, 4, 19, 12, 32, 1, 16, 15, 14]),
        (37, 5, 88172645463325437, &[27, 23, 19, 13, 18, 22, 9, 16, 1, 6, 15, 21, 12, 29, 14, 0, 5, 17, 20, 31, 10, 3, 8, 7, 24, 25, 32, 4, 11, 28, 30, 2, 26, 33, 34, 35, 36]),
        (64, 2, 88172645463325380, &[32, 33, 10, 11, 15, 63, 62, 61, 60, 58, 55, 48, 47, 46, 45, 16, 17, 18, 44, 43, 20, 21, 22, 41, 6, 25, 39, 31, 40, 9, 12, 8, 28, 27, 34, 35, 36, 37, 38, 26, 7, 23, 42, 19, 14, 29, 30, 13, 24, 49, 50, 51, 52, 53, 54, 5, 56, 57, 4, 59, 3, 2, 1, 0]),
        (64, 3, 88172645463325444, &[18, 62, 60, 58, 56, 53, 48, 47, 8, 45, 44, 11, 12, 43, 39, 15, 38, 36, 16, 52, 61, 21, 22, 23, 2, 3, 26, 27, 57, 4, 55, 31, 5, 33, 49, 35, 17, 37, 6, 46, 40, 41, 42, 9, 10, 32, 30, 7, 54, 34, 50, 51, 19, 14, 13, 0, 29, 28, 25, 59, 24, 20, 1, 63]),
        (64, 5, 88172645463325572, &[30, 13, 25, 37, 48, 36, 50, 32, 20, 19, 28, 0, 58, 27, 29, 56, 52, 55, 10, 59, 1, 54, 42, 33, 63, 2, 26, 11, 18, 15, 8, 31, 60, 6, 45, 44, 5, 3, 43, 39, 40, 16, 12, 62, 9, 34, 46, 41, 24, 49, 23, 51, 22, 47, 21, 17, 14, 57, 53, 35, 7, 61, 38, 4]),
        (150, 2, 88172645463325552, &[111, 75, 2, 3, 4, 5, 149, 147, 8, 9, 146, 145, 144, 13, 14, 15, 143, 17, 18, 19, 20, 76, 22, 142, 24, 25, 141, 27, 28, 29, 30, 31, 140, 33, 34, 138, 136, 134, 38, 39, 133, 41, 128, 43, 44, 126, 46, 124, 48, 49, 50, 51, 123, 53, 54, 55, 56, 122, 58, 121, 60, 120, 118, 117, 115, 65, 66, 67, 112, 0, 70, 110, 72, 73, 64, 109, 107, 77, 106, 103, 99, 81, 94, 83, 84, 85, 88, 87, 59, 47, 90, 91, 92, 93, 82, 95, 96, 97, 98, 80, 100, 101, 119, 79, 104, 105, 78, 21, 108, 1, 71, 69, 68, 113, 114, 74, 116, 86, 89, 63, 23, 62, 57, 52, 102, 125, 45, 127, 42, 129, 130, 131, 132, 40, 37, 135, 36, 137, 35, 139, 32, 26, 61, 16, 12, 11, 10, 7, 148, 6]),
        (150, 3, 88172645463325702, &[70, 29, 2, 3, 149, 93, 95, 7, 8, 9, 10, 91, 12, 13, 89, 86, 147, 17, 146, 19, 20, 141, 85, 138, 97, 25, 26, 82, 28, 59, 128, 31, 32, 33, 81, 35, 99, 134, 133, 132, 40, 79, 101, 102, 103, 107, 30, 72, 108, 49, 111, 67, 47, 53, 112, 62, 118, 57, 61, 124, 60, 58, 122, 116, 115, 113, 123, 51, 125, 109, 94, 22, 1, 129, 44, 43, 76, 77, 42, 130, 36, 136, 27, 83, 24, 126, 148, 87, 88, 14, 96, 11, 6, 5, 37, 92, 90, 84, 98, 80, 100, 78, 75, 74, 104, 105, 106, 73, 71, 69, 110, 68, 66, 65, 114, 64, 63, 117, 56, 119, 120, 121, 55, 54, 52, 50, 48, 127, 46, 45, 41, 131, 39, 38, 0, 135, 34, 137, 23, 139, 140, 21, 142, 143, 144, 145, 18, 16, 15, 4]),
        (150, 5, 88172645463326002, &[128, 97, 2, 53, 56, 5, 44, 60, 136, 132, 76, 127, 149, 110, 129, 122, 120, 40, 116, 81, 35, 21, 94, 31, 13, 25, 109, 23, 26, 24, 30, 50, 96, 0, 92, 20, 90, 37, 82, 114, 17, 10, 72, 140, 6, 59, 4, 47, 48, 144, 111, 15, 52, 112, 54, 19, 46, 28, 58, 18, 105, 104, 117, 118, 119, 65, 16, 113, 68, 69, 123, 34, 88, 86, 137, 51, 11, 77, 134, 83, 38, 130, 70, 98, 135, 85, 7, 87, 3, 89, 36, 12, 71, 93, 125, 124, 79, 133, 145, 66, 67, 63, 102, 62, 147, 148, 106, 45, 115, 57, 27, 1, 49, 75, 22, 108, 107, 103, 101, 100, 99, 121, 29, 32, 95, 33, 126, 14, 91, 84, 39, 131, 9, 80, 78, 41, 8, 74, 138, 139, 73, 141, 142, 143, 42, 64, 146, 61, 43, 55]),
    ];

    /// Elements with equal keys end up where `sort.Slice` puts them. The
    /// expected orders were printed by this Go program:
    ///
    /// ```go
    /// type el struct{ key uint64; id int }
    /// func keys(n int, modulus, seed uint64) []el {
    ///     x := seed; out := make([]el, n)
    ///     for i := range out { x ^= x << 13; x ^= x >> 7; x ^= x << 17; out[i] = el{x % modulus, i} }
    ///     return out
    /// }
    /// // for each (n, modulus, seed): v := keys(...);
    /// // sort.Slice(v, func(i, j int) bool { return v[i].key < v[j].key }); print the ids
    /// ```
    #[test]
    fn matches_go_on_equal_keys() {
        for (n, modulus, seed, want) in VECTORS {
            assert_eq!(
                sorted_ids(*n, *modulus, *seed),
                *want,
                "n={n} modulus={modulus} seed={seed}"
            );
        }
    }
}
