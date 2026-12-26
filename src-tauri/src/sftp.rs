use crate::vault::SshKeyManager;
use russh::*;
use russh_sftp::client::SftpSession;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RemoteFile {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: Option<u32>,
    pub modified: Option<u64>,
}

/// Simple SSH client for SFTP operations
#[derive(Clone)]
struct SftpClient {
    app_handle: AppHandle,
    host: String,
    port: u16,
}

impl client::Handler for SftpClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Non-interactive: only an already-trusted key is accepted.
        self.app_handle
            .state::<SshKeyManager>()
            .check_non_interactive(&self.host, self.port, server_public_key)
            .await
    }
}

fn require_password_auth(password: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("SFTP requires password-based authentication. \
             SSH key authentication is not yet supported for SFTP operations."
            .to_string());
    }
    Ok(())
}

/// Progress callback for file transfer operations
pub type ProgressCallback = Box<dyn Fn(u64, u64) + Send + Sync>;

const SFTP_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const SFTP_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// Connects to `host`:`port`. Non-interactive: the host key must already be trusted.
async fn connect(
    app_handle: AppHandle,
    host: &str,
    port: u16,
) -> Result<client::Handle<SftpClient>, String> {
    let handler = SftpClient { app_handle, host: host.to_string(), port };
    let config = client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        ..Default::default()
    };
    crate::ssh_connect::connect_with_diagnostics(
        Arc::new(config),
        host,
        port,
        handler,
        Duration::from_secs(10),
    )
    .await
}

/// Authenticates with the password and opens the SFTP subsystem on a new channel.
async fn open_sftp(
    session: &mut client::Handle<SftpClient>,
    username: &str,
    password: &str,
) -> Result<SftpSession, String> {
    tokio::time::timeout(SFTP_OPEN_TIMEOUT, async {
        let auth_res = session
            .authenticate_password(username, password)
            .await
            .map_err(|e| format!("Authentication error: {}", e))?;
        if !matches!(auth_res, client::AuthResult::Success) {
            return Err("Authentication failed".to_string());
        }
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| format!("Failed to open channel: {}", e))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("Failed to request SFTP subsystem: {}", e))?;
        SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| format!("Failed to create SFTP session: {}", e))
    })
    .await
    .map_err(|_| "SFTP session setup timed out".to_string())?
}

/// Ends the SSH session, whatever the operation's result.
async fn disconnect(session: &client::Handle<SftpClient>) {
    let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
}

/// Upload a file to a remote host via SFTP
pub async fn upload_file(
    app_handle: AppHandle,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    local_path: &str,
    remote_path: &str,
    progress_callback: Option<ProgressCallback>,
) -> Result<(), String> {
    require_password_auth(password)?;

    // Canonicalize the source path to prevent symlink attacks and use a resolved path for reading.
    let resolved_local_path = Path::new(local_path)
        .canonicalize()
        .map_err(|_| format!("Local file not found or cannot be resolved: {}", local_path))?;

    // Connect to SSH
    let mut session = connect(app_handle, host, port).await?;

    let result = async {
        let sftp = open_sftp(&mut session, username, password).await?;

        // Read local file (use canonical path)
        let mut local_file = fs::File::open(&resolved_local_path)
            .await
            .map_err(|e| format!("Failed to open local file: {}", e))?;

        let file_size = local_file
            .metadata()
            .await
            .map_err(|e| format!("Failed to get file metadata: {}", e))?
            .len();

        // Create remote file
        let mut remote_file = sftp
            .create(remote_path)
            .await
            .map_err(|e| format!("Failed to create remote file: {}", e))?;

        // Transfer data in chunks
        let mut buffer = vec![0u8; 32768]; // 32KB chunks
        let mut bytes_transferred = 0u64;

        loop {
            let bytes_read = local_file
                .read(&mut buffer)
                .await
                .map_err(|e| format!("Failed to read local file: {}", e))?;

            if bytes_read == 0 {
                break;
            }

            remote_file
                .write_all(&buffer[..bytes_read])
                .await
                .map_err(|e| format!("Failed to write to remote file: {}", e))?;

            bytes_transferred += bytes_read as u64;

            // Call progress callback if provided
            if let Some(ref callback) = progress_callback {
                callback(bytes_transferred, file_size);
            }
        }

        // Close files
        remote_file
            .shutdown()
            .await
            .map_err(|e| format!("Failed to close remote file: {}", e))?;

        sftp.close()
            .await
            .map_err(|e| format!("Failed to close SFTP session: {}", e))?;

        Ok(())
    }
    .await;

    // Explicitly disconnect SSH session regardless of result
    disconnect(&session).await;

    result
}

/// Download a file from a remote host via SFTP
pub async fn download_file(
    app_handle: AppHandle,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    remote_path: &str,
    local_path: &str,
    progress_callback: Option<ProgressCallback>,
) -> Result<(), String> {
    require_password_auth(password)?;

    let mut session = connect(app_handle, host, port).await?;

    let result = async {
        let sftp = open_sftp(&mut session, username, password).await?;

        // Open remote file
        let mut remote_file = sftp
            .open(remote_path)
            .await
            .map_err(|e| format!("Failed to open remote file: {}", e))?;

        // Get file size
        let file_attrs = sftp
            .metadata(remote_path)
            .await
            .map_err(|e| format!("Failed to get remote file metadata: {}", e))?;

        let file_size = file_attrs.size.unwrap_or(0);

        // Canonicalize the destination path to prevent directory traversal (e.g. ../../etc/passwd).
        // Resolve the parent directory to its canonical form, then re-attach the file name.
        let local_path_buf = std::path::Path::new(local_path);
        let parent_dir = local_path_buf
            .parent()
            .ok_or_else(|| "Invalid local path: missing parent directory".to_string())?;
        let resolved_local_path = if parent_dir.as_os_str().is_empty() {
            // Bare filename — resolve relative to current dir
            local_path_buf.to_path_buf()
        } else {
            let canonical_parent = parent_dir.canonicalize().map_err(|_| {
                "Download directory does not exist or cannot be resolved".to_string()
            })?;
            let file_name = local_path_buf
                .file_name()
                .ok_or_else(|| "Invalid local path: missing file name".to_string())?;
            canonical_parent.join(file_name)
        };

        // Download into a sibling temp file and rename on success so an existing destination
        // file is never truncated/deleted on failure, and a cancelled/timed-out future always
        // removes its partial temp file via Drop.
        struct TempFileGuard {
            path: Option<std::path::PathBuf>,
        }
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                if let Some(ref p) = self.path {
                    let _ = std::fs::remove_file(p);
                }
            }
        }

        let parent_dir = resolved_local_path
            .parent()
            .ok_or_else(|| "Invalid local path: missing parent directory".to_string())?;
        let temp_name = format!(".quasar-download-{}.tmp", uuid::Uuid::new_v4());
        let temp_path = parent_dir.join(temp_name);
        let mut temp_guard = TempFileGuard {
            path: Some(temp_path.clone()),
        };

        let mut open_opts = fs::OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            open_opts.mode(0o600);
        }
        let mut local_file = open_opts
            .open(&temp_path)
            .await
            .map_err(|e| format!("Failed to create temporary download file: {}", e))?;

        let mut buffer = vec![0u8; 32768]; // 32KB chunks
        let mut bytes_transferred = 0u64;

        loop {
            let bytes_read = tokio::time::timeout(
                Duration::from_secs(60),
                remote_file.read(&mut buffer),
            )
            .await
            .map_err(|_| "Timed out reading remote file".to_string())?
            .map_err(|e| format!("Failed to read remote file: {}", e))?;

            if bytes_read == 0 {
                break;
            }

            local_file
                .write_all(&buffer[..bytes_read])
                .await
                .map_err(|e| format!("Failed to write to local file: {}", e))?;

            bytes_transferred += bytes_read as u64;

            if let Some(ref callback) = progress_callback {
                callback(bytes_transferred, file_size);
            }
        }

        match fs::metadata(&resolved_local_path).await {
            Ok(metadata) => {
                let permissions = metadata.permissions();
                #[cfg(windows)]
                if permissions.readonly() {
                    return Err("Download destination is read-only".to_string());
                }
                local_file
                    .set_permissions(permissions)
                    .await
                    .map_err(|e| format!("Failed to preserve download permissions: {}", e))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("Failed to read download destination metadata: {}", error));
            }
        }

        local_file
            .sync_all()
            .await
            .map_err(|e| format!("Failed to sync local file: {}", e))?;
        drop(local_file);

        fs::rename(&temp_path, &resolved_local_path)
            .await
            .map_err(|e| format!("Failed to finalize downloaded file: {}", e))?;
        temp_guard.path = None;

        sftp.close()
            .await
            .map_err(|e| format!("Failed to close SFTP session: {}", e))?;

        Ok(())
    }
    .await;

    // Explicitly disconnect SSH session regardless of result
    disconnect(&session).await;

    result
}

/// List files in a remote directory via SFTP
pub async fn list_directory(
    app_handle: AppHandle,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    remote_path: &str,
) -> Result<Vec<RemoteFile>, String> {
    require_password_auth(password)?;

    let mut session = connect(app_handle, host, port).await?;

    let result = async {
        let sftp = open_sftp(&mut session, username, password).await?;

        // Read directory - russh-sftp returns a Vec of entries
        let entries = tokio::time::timeout(SFTP_LIST_TIMEOUT, sftp.read_dir(remote_path))
            .await
            .map_err(|_| "Reading remote directory timed out".to_string())?
            .map_err(|e| format!("Failed to read directory: {}", e))?;

        let files: Vec<RemoteFile> = entries
            .into_iter()
            .map(|entry| {
                let attrs = entry.metadata();
                RemoteFile {
                    name: entry.file_name(),
                    is_dir: attrs.is_dir(),
                    size: attrs.size.unwrap_or(0),
                    permissions: attrs.permissions,
                    modified: attrs.mtime.map(|m| m as u64),
                }
            })
            .collect();

        sftp.close()
            .await
            .map_err(|e| format!("Failed to close SFTP session: {}", e))?;

        Ok(files)
    }
    .await;

    // Explicitly disconnect SSH session
    disconnect(&session).await;

    result
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sftp_refuses_an_empty_password() {
        let err = require_password_auth("").unwrap_err();
        assert!(err.contains("password-based authentication"), "{err}");
        assert!(err.contains("not yet supported"), "{err}");
    }

    #[test]
    fn sftp_accepts_any_non_empty_password() {
        assert!(require_password_auth("x").is_ok());
        // Whitespace is a legal (if unwise) password; it is not treated as "none".
        assert!(require_password_auth(" ").is_ok());
    }
}
