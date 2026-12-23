//! The threads of a whole-program search.

/// A private pool respects --threads without changing Rayon's process-wide pool. WebAssembly
/// and --threads 1 do all work on the calling thread.
pub(super) struct Workers {
    #[cfg(not(target_arch = "wasm32"))]
    pool: Option<rayon::ThreadPool>,
}

impl Workers {
    pub fn new(threads: u8) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let pool = (threads > 1)
                .then(|| {
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(usize::from(threads))
                        .thread_name(|i| format!("hakana-dataflow-{i}"))
                        .build()
                        .inspect_err(|error| {
                            log::warn!("Cannot start dataflow workers; using one thread: {error}");
                        })
                        .ok()
                })
                .flatten();
            Self { pool }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = threads;
            Self {}
        }
    }

    pub fn count(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool {
            return pool.current_num_threads();
        }
        1
    }

    /// `run` for each item, on the workers. The results have the order of the items, whatever
    /// the order in which they are done.
    pub fn map<I: Send, T: Send>(
        &self,
        items: Vec<I>,
        run: impl Fn(usize, I) -> T + Sync + Send,
    ) -> Vec<T> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool
            && items.len() > 1
        {
            use rayon::prelude::*;
            return pool.install(|| {
                items
                    .into_par_iter()
                    .enumerate()
                    .with_max_len(1)
                    .map(|(index, item)| run(index, item))
                    .collect()
            });
        }
        items
            .into_iter()
            .enumerate()
            .map(|(index, item)| run(index, item))
            .collect()
    }
}
