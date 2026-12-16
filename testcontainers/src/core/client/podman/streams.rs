use futures::{stream, StreamExt, TryStreamExt};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::*;
use crate::core::{
    client::exec::ExecResult,
    logs::{stream::LogStream, LogFrame, WaitingStreamWrapper},
};

// Libpod multiplexes logs (even for a TTY) and non-TTY exec with a
// stream byte, three reserved bytes and a big-endian payload length.
async fn frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<LogFrame>> {
    let mut header = [0; 8];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;
    let length = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    if length > 8 * 1024 * 1024 || header[1..4] != [0; 3] || !matches!(header[0], 1 | 2) {
        return Err(io::Error::other("invalid Libpod stream frame"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data).await?;
    Ok(Some(if header[0] == 1 {
        LogFrame::StdOut(data.into())
    } else {
        LogFrame::StdErr(data.into())
    }))
}

fn frames<R: AsyncRead + Unpin + Send + 'static>(input: R, budget: Option<usize>) -> LogStream {
    LogStream::new(
        stream::try_unfold((input, budget), |(mut input, mut budget)| async move {
            let Some(record) = frame(&mut input).await? else {
                return Ok(None);
            };
            // Exec waits can consume one stream or wait for exit before reading
            // either. Bound both queued payload and overhead for tiny frames.
            if let Some(left) = &mut budget {
                *left = left
                    .checked_sub(record.bytes().len() + 128)
                    .ok_or_else(|| io::Error::other("Libpod exec output limit exceeded"))?;
            }
            Ok(Some((record, (input, budget))))
        })
        .boxed(),
    )
}

impl Podman {
    pub(in crate::core::client) fn logs(
        &self,
        container: &str,
        stdout: bool,
        stderr: bool,
        follow: bool,
    ) -> LogStream {
        let api = self.api.clone();
        let route = format!(
            "/containers/{container}/logs?stdout={stdout}&stderr={stderr}&follow={follow}&tail=all"
        );
        let open = stream::once(async move {
            let body = api.success(Method::GET, &route, Bytes::new()).await?;
            Ok::<_, io::Error>(frames(transport::reader(body), None))
        });
        LogStream::new(open.try_flatten().boxed())
    }

    pub(in crate::core::client) async fn exec(
        &self,
        container: &str,
        cmd: Vec<String>,
        env: HashMap<String, String>,
    ) -> Result<ExecResult, ClientError> {
        let env: Vec<_> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        let config = json!({"AttachStdout":true,"AttachStderr":true,"Cmd":cmd,"Env":env});
        let reply = self
            .api
            .send(
                Method::POST,
                &format!("/containers/{container}/exec"),
                config.to_string(),
            )
            .await?;
        let response = serde_json::from_slice(&reply).map_err(io::Error::other)?;
        let id = id(&response)?.to_owned();
        let response = self
            .api
            .request(
                Method::POST,
                &format!("/exec/{id}/start"),
                Bytes::from_static(br#"{"Detach":false,"Tty":false}"#),
            )
            .await?;
        if response.status() != 101 {
            return Err(io::Error::other(format!(
                "Libpod exec upgrade failed: HTTP {}",
                response.status()
            ))
            .into());
        }
        let stream = hyper::upgrade::on(response)
            .await
            .map_err(io::Error::other)?;
        let (stdout, stderr) = frames(TokioIo::new(stream), Some(16 * 1024 * 1024))
            .split()
            .await;
        Ok(ExecResult {
            id,
            stdout: WaitingStreamWrapper::new(stdout).enable_cache(),
            stderr: WaitingStreamWrapper::new(stderr).enable_cache(),
        })
    }

    pub(in crate::core::client) async fn inspect_exec(
        &self,
        id: &str,
    ) -> Result<ExecInspectResponse, ClientError> {
        let info = self.api.get(&format!("/exec/{id}/json")).await?;
        let running = info["Running"]
            .as_bool()
            .ok_or_else(|| io::Error::other("missing Libpod exec state"))?;
        let exit_code = if running {
            None
        } else {
            Some(
                info["ExitCode"]
                    .as_i64()
                    .ok_or_else(|| io::Error::other("missing Libpod exec exit code"))?,
            )
        };
        Ok(ExecInspectResponse {
            running: Some(running),
            exit_code,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn dropping_both_readers_closes_silent_exec() {
        let (mut peer, stream) = tokio::io::duplex(128);
        let (out, err) = frames(stream, Some(128)).split().await;
        tokio::task::yield_now().await;
        drop((out, err));
        let mut buf = [0];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), peer.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn malformed_or_oversized_frames_fail_without_allocating_payloads() {
        for mut input in [
            &[2, 0][..],
            &[1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
            &[3, 0, 0, 0, 0, 0, 0, 1, 1],
            &[1, 0, 0, 0, 0, 0, 0, 2, 1],
        ] {
            assert!(frame(&mut input).await.is_err());
        }
        let mut input = frames(&[1, 0, 0, 0, 0, 0, 0, 1, 1][..], Some(1));
        assert!(input.next().await.unwrap().is_err());
    }
}
