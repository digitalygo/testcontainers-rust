use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

use super::*;
use crate::core::BuildImageOptions;

impl Podman {
    pub(in crate::core::client) async fn image_exists(&self, image: &str) -> io::Result<bool> {
        self.api
            .exists(&format!("/images/{}/exists", query(image)))
            .await
    }

    pub(super) async fn image_metadata(&self, image: &str) -> io::Result<Value> {
        let metadata = self
            .api
            .get(&format!("/images/{}/json", query(image)))
            .await?;
        id(&metadata)?;
        Ok(metadata)
    }

    pub(in crate::core::client) async fn pull(
        &self,
        image: &str,
        platform: Option<&str>,
    ) -> Result<(), ClientError> {
        if platform.is_some() {
            return Err(ClientError::UnsupportedPodman("platform override"));
        }
        // No X-Registry-Auth override: the local service uses the rootless
        // user's containers/image credentials and registry policy.
        let route = format!(
            "/images/pull?quiet=true&policy=always&reference={}",
            query(image)
        );
        let bytes = self.api.send(Method::POST, &route, Bytes::new()).await?;
        let report: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if let Some(message) = report["error"].as_str() {
            return Err(io::Error::other(format!("pull {image}: {message}")).into());
        }
        if !report["id"].is_string() {
            return Err(io::Error::other("missing Libpod pull result").into());
        }
        Ok(())
    }

    pub(in crate::core::client) async fn build(
        &self,
        image: &str,
        tar: Bytes,
        options: BuildImageOptions,
    ) -> Result<(), ClientError> {
        let args = serde_json::to_string(&options.build_args).map_err(io::Error::other)?;
        let route = format!(
            "/build?t={}&dockerfile=Dockerfile&rm=true&pullpolicy=missing&nocache={}&buildargs={}",
            query(image),
            options.no_cache,
            query(&args)
        );
        let body = self.api.success(Method::POST, &route, tar).await?;
        tokio::time::timeout(
            Duration::from_secs(600),
            build_result(transport::reader(body)),
        )
        .await
        .map_err(io::Error::other)??;
        Ok(())
    }
}

// Like pkg/bindings/images/build.go, require an image ID before EOF, not
// merely HTTP 200. Never retain or log the full (possibly sensitive) output.
async fn build_result(input: impl AsyncRead + Unpin) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let mut success = false;
    loop {
        line.clear();
        let n = (&mut reader)
            .take(1024 * 1024)
            .read_until(b'\n', &mut line)
            .await?;
        if n == 0 {
            break;
        }
        let step: Value = serde_json::from_slice(&line)?;
        if !step["error"].is_null() || !step["errorDetail"].is_null() {
            return Err(io::Error::other("Libpod image build failed"));
        }
        if let Some(stream) = step["stream"].as_str() {
            let id = stream.trim();
            success |= id.len() >= 12 && id.bytes().all(|b| b.is_ascii_hexdigit());
        }
    }
    if !success {
        return Err(io::Error::other("Libpod build ended without an image ID"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn build_requires_successful_final_report() {
        for body in [
            "",
            "{\"stream\":\"STEP 1\"}\n",
            "{\"stream\":\"abcdef012345\"}\n{\"errorDetail\":{}}\n",
        ] {
            assert!(build_result(body.as_bytes()).await.is_err());
        }
        build_result(b"{\"stream\":\"abcdef012345\\n\"}\n".as_slice())
            .await
            .unwrap();
    }
}
