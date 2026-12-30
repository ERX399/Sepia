//! Synchronization for background job tests.

use std::sync::{Arc, Barrier};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

/// Meet just before registration, after both callers prepared their jobs.
/// Blocking threads keep the runtime free to drive the actual workers.
pub async fn race<T: Send + 'static>(
    start: impl Fn(usize, &Barrier) -> T + Send + Sync + 'static,
) -> [T; 2] {
    let start = Arc::new(start);
    let barrier = Arc::new(Barrier::new(2));
    let [a, b] = [0, 1].map(|i| {
        let start = start.clone();
        let barrier = barrier.clone();
        tokio::task::spawn_blocking(move || start(i, &barrier))
    });
    [a.await.unwrap(), b.await.unwrap()]
}

pub async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .expect("job did not make progress")
}

pub async fn finished<T>(outcome: &watch::Sender<Option<T>>) {
    let mut receiver = outcome.subscribe();
    drop(bounded(receiver.wait_for(Option::is_some)).await.unwrap());
}

/// An optional pause on one test job, armed before releasing its source.
#[derive(Default)]
pub struct Pause(std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>);

impl Pause {
    pub fn arm(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrive, arrived) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *self.0.lock().unwrap() = Some((arrive, resume));
        (arrived, release)
    }

    pub async fn wait(&self) {
        let gate = self.0.lock().unwrap().take();
        if let Some((arrive, resume)) = gate {
            arrive.send(()).unwrap();
            resume.await.unwrap();
        }
    }
}

pub async fn state(directory: &std::path::Path) -> crate::server::AppState {
    let store = crate::Store::connect(&directory.join("jobs.db"))
        .await
        .unwrap();
    let mut state = crate::server::AppState::for_testing(store).await;
    state.data_directory = directory.to_owned();
    state.http.lock().unwrap().1 = reqwest::Client::builder().no_proxy().build().unwrap();
    state
}

/// Each request reports its arrival and waits for its own response.
pub async fn source() -> (
    String,
    mpsc::UnboundedReceiver<oneshot::Sender<&'static str>>,
) {
    let (requests, received) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move || {
            let requests = requests.clone();
            async move {
                let (release, response) = oneshot::channel::<&'static str>();
                requests.send(release).unwrap();
                response.await.unwrap_or_default()
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}
