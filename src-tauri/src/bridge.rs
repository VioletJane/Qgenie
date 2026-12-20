//! State access and executor shared by the RPC handlers.
#[cfg(feature="desktop")]
pub(crate) use tauri::{AppHandle, State, Manager, Emitter, async_runtime};

#[cfg(feature="desktop")]
pub(crate) fn spawn<F>(f: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    async_runtime::handle().inner().spawn(f)
}

#[cfg(not(feature="desktop"))]
pub(crate) use headless::*;

#[cfg(not(feature="desktop"))]
mod headless {
    use std::sync::Arc;
    use crate::AppState;

    pub(crate) type State<'a,T> = &'a T;
    #[derive(Clone)]
    pub(crate) struct AppHandle(pub Arc<AppState>);
    pub(crate) trait Manager {
        fn state<T: 'static>(&self) -> &T;
        fn try_state<T: 'static>(&self) -> Option<&T>;
    }
    impl Manager for AppHandle {
        fn state<T: 'static>(&self) -> &T { self.try_state().expect("unregistered state") }
        fn try_state<T: 'static>(&self) -> Option<&T> {
            (&*self.0 as &dyn std::any::Any).downcast_ref()
        }
    }
    // Web subscribers are notified separately by broadcast_event.
    pub(crate) trait Emitter {
        fn emit<S:serde::Serialize>(&self, _: &str, _:S) -> Result<(),String> { Ok(()) }
        fn emit_to<S:serde::Serialize>(&self, _: &str, _: &str, _:S) -> Result<(),String> {
            Err("该工具需要桌面插件界面".into())
        }
    }
    impl Emitter for AppHandle {}

    pub(crate) use async_runtime::spawn;
    pub(crate) mod async_runtime {
        use std::{future::Future, sync::LazyLock};
        use tokio::{runtime::Runtime, task::JoinHandle};
        static RT: LazyLock<Runtime> = LazyLock::new(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("qgenie-io")
                .enable_all()
                .build()
                .expect("tokio")
        });
        pub fn block_on<F:Future>(f:F)->F::Output { RT.block_on(f) }
        pub fn spawn<F>(f:F)->JoinHandle<F::Output>
        where F:Future+Send+'static, F::Output:Send+'static {
            RT.spawn(f)
        }
        pub fn spawn_blocking<T:Send+'static>(f:impl FnOnce()->T+Send+'static)->JoinHandle<T> {
            RT.spawn_blocking(f)
        }
    }
}
