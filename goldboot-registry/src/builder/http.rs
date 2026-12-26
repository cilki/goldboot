use anyhow::Result;
use axum::{Router, body::Bytes, routing::get};
use tokio::{net::TcpListener, runtime::Runtime};
use tracing::{debug, info};

/// Serves files to a build's VM until it's dropped.
pub struct HttpServer {
    pub port: u16,
    /// Runs the server, which stops along with it
    _runtime: Runtime,
}

impl HttpServer {
    /// Where a VM reaches the host's loopback interface, which is the only one
    /// the server listens on: the files can have passwords in them.
    pub const ADDRESS: &str = "10.0.2.2";

    /// Serve the given files, each at the root under its name.
    pub fn serve<const N: usize>(files: [(&'static str, Vec<u8>); N]) -> Result<Self> {
        let mut router = Router::new();
        for (name, data) in files {
            let data = Bytes::from(data);
            router = router.route(
                &format!("/{name}"),
                get(move || async move {
                    debug!(name, "Serving file to the VM");
                    data
                }),
            );
        }

        let runtime = Runtime::new()?;
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
        let port = listener.local_addr()?.port();
        info!(port, "Starting HTTP server");
        runtime.spawn(async move { axum::serve(listener, router).await });

        Ok(Self {
            port,
            _runtime: runtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::{StatusCode, blocking::get};

    #[test]
    fn serves_files_until_dropped() -> Result<()> {
        let http = HttpServer::serve([("user-data", b"config".to_vec()), ("meta-data", vec![])])?;
        let url = format!("http://127.0.0.1:{}", http.port);

        assert_eq!(get(format!("{url}/user-data"))?.text()?, "config");
        let empty = get(format!("{url}/meta-data"))?;
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(empty.text()?, "");
        assert_eq!(
            get(format!("{url}/vendor-data"))?.status(),
            StatusCode::NOT_FOUND
        );

        drop(http);
        assert!(get(format!("{url}/user-data")).is_err());
        Ok(())
    }
}
