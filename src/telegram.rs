use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;

pub const MAX_FILE_SIZE: u64 = 20 * 1024 * 1024;

#[derive(Clone)]
pub struct Telegram {
    client: Client,
    token: String,
}

#[derive(Deserialize)]
struct Response<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub channel_post: Option<Message>,
    pub edited_channel_post: Option<Message>,
}

#[derive(Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
    #[serde(default)]
    pub photo: Vec<Photo>,
    pub document: Option<Document>,
}

#[derive(Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub username: Option<String>,
}

#[derive(Deserialize)]
pub struct User {
    pub id: i64,
    pub username: Option<String>,
}

#[derive(Deserialize)]
pub struct Photo {
    pub file_id: String,
    pub file_unique_id: String,
    pub file_size: Option<u64>,
    pub width: u32,
    pub height: u32,
}

#[derive(Deserialize)]
pub struct Document {
    pub file_id: String,
    pub file_unique_id: String,
    pub file_size: Option<u64>,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
}

#[derive(Deserialize)]
struct File {
    file_path: Option<String>,
    file_size: Option<u64>,
}

impl Telegram {
    pub fn new(token: String) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(90))
                .build()?,
            token,
        })
    }

    pub async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        let response = self
            .client
            .post(format!(
                "https://api.telegram.org/bot{}/{method}",
                self.token
            ))
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        let response: Response<T> = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method}: HTTP {status}"))?;
        if !response.ok {
            bail!(
                "Telegram {method}: {}",
                response.description.unwrap_or_else(|| status.to_string())
            );
        }
        response.result.context("Telegram response has no result")
    }

    pub async fn updates(&self, offset: i64) -> Result<Vec<Update>> {
        self.call(
            "getUpdates",
            json!({
                "offset": offset,
                "timeout": 30,
                "limit": 100,
                "allowed_updates": ["message", "channel_post", "edited_channel_post"]
            }),
        )
        .await
    }

    pub async fn send(&self, chat_id: i64, text: &str) -> Result<()> {
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(3500) {
            self.call::<Value>(
                "sendMessage",
                json!({
                    "chat_id": chat_id,
                    "text": chunk.iter().collect::<String>()
                }),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn download(&self, file_id: &str) -> Result<Bytes> {
        let file: File = self.call("getFile", json!({"file_id": file_id})).await?;
        ensure!(
            file.file_size.unwrap_or(0) <= MAX_FILE_SIZE,
            "File exceeds Telegram's 20 MiB download limit"
        );
        let path = file
            .file_path
            .context("Telegram file has no download path")?;
        let mut response = self
            .client
            .get(format!(
                "https://api.telegram.org/file/bot{}/{path}",
                self.token
            ))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.content_length().unwrap_or(0) <= MAX_FILE_SIZE,
            "Download exceeds 20 MiB"
        );
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                (data.len() + chunk.len()) as u64 <= MAX_FILE_SIZE,
                "Download exceeds 20 MiB"
            );
            data.extend_from_slice(&chunk);
        }
        ensure!(!data.is_empty(), "Telegram returned an empty file");
        Ok(data.into())
    }
}
