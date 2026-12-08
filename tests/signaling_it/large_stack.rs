use std::future::Future;

pub(super) fn run_with_large_stack<F, Fut, T>(name: &str, fut_fn: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    const STACK_SIZE: usize = 16 * 1024 * 1024;
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build integration test runtime")
                .block_on(fut_fn())
        })
        .expect("spawn large-stack integration test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
