//! How much work may run at once, given how many files this process can have open.

/// What each worker needs that opens files by their path: there are at most two
/// directories open on the way to a file.
pub(crate) const DESCRIPTORS_PER_PATH: usize = 3;

/// Left for everything else, such as the connection, the terminal, the journal, and the
/// directories that stay open during a sync.
const RESERVED_DESCRIPTORS: usize = 64;

/// How many of at most `limit` workers can run if each opens that many files at a time.
/// Only one kind of work runs at once, so that all kinds share the same budget.
pub(crate) fn workers(limit: usize, descriptors_each: usize) -> usize {
    workers_within(descriptor_budget(), limit, descriptors_each)
}

fn workers_within(budget: usize, limit: usize, descriptors_each: usize) -> usize {
    limit.min(budget / descriptors_each.max(1)).max(1)
}

/// How many files all concurrent work together may keep open.
fn descriptor_budget() -> usize {
    #[cfg(test)]
    if let Some(soft_limit) = tests::SOFT_LIMIT.with(|limit| limit.get()) {
        return budget_from(Some(soft_limit));
    }
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
        return budget_from(None);
    }
    let soft = unsafe { limit.assume_init() }.rlim_cur;
    budget_from(
        (soft != libc::RLIM_INFINITY).then(|| soft.min(usize::MAX as libc::rlim_t) as usize),
    )
}

fn budget_from(soft_limit: Option<usize>) -> usize {
    match soft_limit {
        // Even a low limit has to leave something for both.
        Some(limit) => limit - RESERVED_DESCRIPTORS.min(limit / 2),
        None => usize::MAX,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// What this thread takes for the limit of the process.
        pub(crate) static SOFT_LIMIT: std::cell::Cell<Option<usize>> = std::cell::Cell::new(None);
    }

    #[test]
    fn workers_fit_into_the_descriptor_limit() {
        for (soft_limit, expected) in [
            (None, 64),
            (Some(1_048_576), 64),
            (Some(1024), 64),
            // The default on macOS.
            (Some(256), 64),
            (Some(100), 16),
            (Some(48), 8),
            (Some(4), 1),
            (Some(0), 1),
        ] {
            let budget = budget_from(soft_limit);
            let workers = workers_within(budget, 64, DESCRIPTORS_PER_PATH);
            assert_eq!(workers, expected, "{:?}", soft_limit);
        }
        assert_eq!(workers_within(usize::MAX, 0, 0), 1);
        assert_eq!(workers_within(100, 512, 1), 100);
    }
}
