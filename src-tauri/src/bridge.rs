//! State access and executor shared by the RPC handlers.
#[cfg(feature="desktop")]
pub(crate) use tauri::{AppHandle, State, Manager, Emitter, async_runtime};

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

    pub(crate) mod async_runtime {
        use std::sync::LazyLock;
        use tokio::runtime::Runtime;
        static RT: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("tokio"));
        pub fn block_on<F:std::future::Future>(f:F)->F::Output { RT.block_on(f) }
        pub fn spawn_blocking<T:Send+'static>(f:impl FnOnce()->T+Send+'static)->tokio::task::JoinHandle<T> {
            RT.spawn_blocking(f)
        }
    }
}
