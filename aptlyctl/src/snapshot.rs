use std::{io::stdout, process::ExitCode};

use aptly_rest::{api::snapshots, AptlyRest, AptlyRestError};
use clap::{Parser, Subcommand};
use color_eyre::Result;
use http::StatusCode;
use tracing::info;

use crate::OutputFormat;

#[derive(Parser, Debug)]
pub struct SnapshotListOpts {
    #[clap(long, value_enum, default_value_t)]
    format: OutputFormat,
}

#[derive(Parser, Debug)]
pub struct SnapshotTestExistsOpts {
    snapshot: String,
}

#[derive(Parser, Debug)]
pub struct SnapshotDropOpts {
    snapshot: String,
    #[clap(long)]
    force: bool,
}

#[derive(Subcommand, Debug)]
pub enum SnapshotCommand {
    List(SnapshotListOpts),
    TestExists(SnapshotTestExistsOpts),
    Drop(SnapshotDropOpts),
}

impl SnapshotCommand {
    pub async fn run(self, aptly: &AptlyRest) -> Result<ExitCode> {
        match self {
            SnapshotCommand::List(args) => {
                let snapshots = aptly.snapshots().await?;
                match args.format {
                    OutputFormat::Name => {
                        let mut names: Vec<_> = snapshots.iter().map(|s| s.name()).collect();
                        names.sort();
                        for name in names {
                            println!("{name}");
                        }
                    }
                    OutputFormat::Json => {
                        serde_json::to_writer_pretty(&mut stdout(), &snapshots)?;
                        println!();
                    }
                    OutputFormat::Yaml => {
                        serde_saphyr::to_io_writer(&mut stdout(), &snapshots)?;
                        println!();
                    }
                }
            }

            SnapshotCommand::TestExists(args) => {
                if let Err(err) = aptly.snapshot(&args.snapshot).get().await {
                    if let AptlyRestError::Request(err) = &err {
                        if err.status() == Some(StatusCode::NOT_FOUND) {
                            return Ok(ExitCode::FAILURE);
                        }
                    }

                    return Err(err.into());
                }
            }

            SnapshotCommand::Drop(args) => {
                aptly
                    .snapshot(&args.snapshot)
                    .delete(&snapshots::DeleteOptions { force: args.force })
                    .await?;
                info!("Deleted snapshot '{}'", args.snapshot);
            }
        }

        Ok(ExitCode::SUCCESS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn run_drop_and_capture_request_line(force: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let request_line = req.lines().next().unwrap_or_default().to_owned();

            let response =
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{}";
            socket.write_all(response.as_bytes()).await.unwrap();
            request_line
        });

        let url = url::Url::parse(&format!("http://{addr}/")).unwrap();
        let aptly = AptlyRest::new(url);
        let cmd = SnapshotCommand::Drop(SnapshotDropOpts {
            snapshot: "my-snap".to_owned(),
            force,
        });
        let exit = cmd.run(&aptly).await.unwrap();
        assert_eq!(exit, ExitCode::SUCCESS);

        server.await.unwrap()
    }

    #[tokio::test]
    async fn snapshot_drop_with_force_sends_force_query_param() {
        let req_line = run_drop_and_capture_request_line(true).await;
        assert_eq!(req_line, "DELETE /api/snapshots/my-snap?force=1 HTTP/1.1");
    }

    #[tokio::test]
    async fn snapshot_drop_without_force_omits_force_query_param() {
        let req_line = run_drop_and_capture_request_line(false).await;
        assert_eq!(req_line, "DELETE /api/snapshots/my-snap? HTTP/1.1");
    }
}
