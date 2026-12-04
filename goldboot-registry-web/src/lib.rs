//! A web UI for goldboot-registry: the images in its library, and its builds
//! with their VM's screen and CPU usage.
//!
//! It runs in the browser as wasm (see `build.sh`), is served by the registry
//! itself (`goldboot-registry --web-dir`), and polls the same `/v1` API
//! the `goldboot` client uses.

pub mod model;

#[cfg(target_arch = "wasm32")]
mod app {
    use crate::model::{BuildList, ImageList};
    use serde::de::DeserializeOwned;
    use slint::{
        ComponentHandle, Image, ModelRc, SharedString, StandardListViewItem, Timer, TimerMode,
        VecModel, Weak,
    };
    use std::{cell::Cell, rc::Rc, time::Duration};
    use wasm_bindgen::prelude::*;

    slint::include_modules!();

    const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

    async fn get(path: &str) -> Result<gloo_net::http::Response, String> {
        let response = gloo_net::http::Request::get(path)
            .send()
            .await
            .map_err(|e| format!("{path}: {e}"))?;
        if !response.ok() {
            return Err(format!("{path}: HTTP {}", response.status()));
        }
        Ok(response)
    }

    async fn get_json<T: DeserializeOwned>(path: &str) -> Result<T, String> {
        get(path)
            .await?
            .json()
            .await
            .map_err(|e| format!("{path}: {e}"))
    }

    /// A build's screen, or `None` when it has none to show.
    async fn screenshot(id: &str) -> Option<Image> {
        let png = get(&format!("/v1/builds/{id}/screenshot"))
            .await
            .ok()?
            .binary()
            .await
            .ok()?;
        Image::load_from_data(&png, Some("png")).ok()
    }

    async fn refresh(app: &Weak<App>) -> Result<(), String> {
        let images: ImageList = get_json("/v1/images").await?;
        let builds: BuildList = get_json("/v1/builds").await?;

        let mut rows = Vec::with_capacity(builds.builds.len());
        // Newest first
        for build in builds.builds.iter().rev() {
            // A finished build still shows its last screen if it had one
            let screen = screenshot(&build.id).await;
            rows.push(BuildRow {
                image: build.image().into(),
                state: build.state_label().into(),
                detail: build.detail().into(),
                cpu: build.cpu_label().into(),
                has_screen: screen.is_some(),
                screen: screen.unwrap_or_default(),
            });
        }

        let images: Vec<ModelRc<StandardListViewItem>> = images
            .images
            .iter()
            .map(|image| {
                let cells: Vec<StandardListViewItem> = image
                    .columns()
                    .into_iter()
                    .map(|cell| StandardListViewItem::from(SharedString::from(cell)))
                    .collect();
                ModelRc::new(VecModel::from(cells))
            })
            .collect();

        if let Some(app) = app.upgrade() {
            app.set_builds(ModelRc::new(VecModel::from(rows)));
            app.set_images(ModelRc::new(VecModel::from(images)));
        }
        Ok(())
    }

    #[wasm_bindgen(start)]
    pub fn start() -> Result<(), JsValue> {
        let app = App::new().map_err(|e| JsValue::from_str(&e.to_string()))?;

        // Skip a tick rather than pile up requests behind a slow registry
        let busy = Rc::new(Cell::new(false));
        let weak = app.as_weak();
        let tick = move || {
            if busy.replace(true) {
                return;
            }
            let busy = busy.clone();
            let weak = weak.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let error = refresh(&weak).await.err().unwrap_or_default();
                if let Some(app) = weak.upgrade() {
                    app.set_error(error.into());
                }
                busy.set(false);
            });
        };
        tick();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, REFRESH_INTERVAL, tick);

        // On the web the event loop runs after this returns, so the window
        // and the timer must outlive it
        app.run().map_err(|e| JsValue::from_str(&e.to_string()))?;
        std::mem::forget(timer);
        std::mem::forget(app);
        Ok(())
    }
}
