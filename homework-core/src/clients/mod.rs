mod chaoxing;
mod ketangpai;
pub mod yuketang;

pub use chaoxing::ChaoxingClient;
pub use ketangpai::KetangpaiClient;
pub use yuketang::YuketangClient;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Run independent read-only course requests concurrently, with a bounded worker pool.
pub(crate) fn parallel_map<T: Send, R: Send>(jobs: Vec<T>, run: impl Fn(T) -> R + Sync) -> Vec<R> {
    use std::sync::Mutex;
    let count = jobs.len().min(4);
    let queue = Mutex::new(jobs.into_iter().enumerate());
    let mut results = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..count {
            let run = &run;
            let queue = &queue;
            workers.push(scope.spawn(move || {
                crate::log::begin_capture();
                let mut results = Vec::new();
                loop {
                    let next = queue.lock().unwrap().next();
                    let Some((i, job)) = next else { break };
                    results.push((i, run(job)));
                }
                (results, crate::log::end_capture())
            }));
        }
        workers
            .into_iter()
            .flat_map(|worker| {
                let (results, log) = worker.join().expect("course worker");
                if !log.is_empty() {
                    crate::log::log_line(log);
                }
                results
            })
            .collect::<Vec<_>>()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod parallel_tests {
    #[test]
    fn preserves_order_and_empty_input() {
        assert_eq!(
            super::parallel_map(vec![4, 3, 2, 1], |x| x * 2),
            vec![8, 6, 4, 2]
        );
        assert!(super::parallel_map(Vec::<u32>::new(), |x| x).is_empty());
    }
}
