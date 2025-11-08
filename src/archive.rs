use crate::{
    config::Config,
    db::{Database, NewJob},
    telegram::{MAX_FILE_SIZE, Message, Telegram},
};
use anyhow::{Result, anyhow};
use object_store::{
    Attribute, Attributes, ObjectStore, PutOptions, aws::AmazonS3Builder, path::Path,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub type SharedDatabase = Arc<Mutex<Database>>;

pub fn with_db<T>(
    database: &SharedDatabase,
    action: impl FnOnce(&mut Database) -> Result<T>,
) -> Result<T> {
    let mut database = database
        .lock()
        .map_err(|_| anyhow!("Database mutex poisoned"))?;
    action(&mut database)
}

pub fn image_job(message: &Message, prefix: &str) -> Option<NewJob> {
    let (file_id, unique_id, size, extension, content_type) = if let Some(photo) = message
        .photo
        .iter()
        .max_by_key(|p| u64::from(p.width) * u64::from(p.height))
    {
        (
            &photo.file_id,
            &photo.file_unique_id,
            photo.file_size,
            "jpg",
            "image/jpeg",
        )
    } else if let Some(document) = &message.document {
        let extension = document
            .file_name
            .as_deref()
            .and_then(|name| name.rsplit('.').next())
            .unwrap_or("");
        let from_extension = match extension.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some(("jpg", "image/jpeg")),
            "png" => Some(("png", "image/png")),
            "gif" => Some(("gif", "image/gif")),
            "webp" => Some(("webp", "image/webp")),
            "avif" => Some(("avif", "image/avif")),
            "heic" => Some(("heic", "image/heic")),
            "heif" => Some(("heif", "image/heif")),
            "tif" | "tiff" => Some(("tiff", "image/tiff")),
            "bmp" => Some(("bmp", "image/bmp")),
            "svg" => Some(("svg", "image/svg+xml")),
            "jxl" => Some(("jxl", "image/jxl")),
            _ => None,
        };
        let (extension, content_type) = match document.mime_type.as_deref() {
            Some("image/jpeg") => ("jpg", "image/jpeg"),
            Some("image/png") => ("png", "image/png"),
            Some("image/gif") => ("gif", "image/gif"),
            Some("image/webp") => ("webp", "image/webp"),
            Some(mime) if mime.starts_with("image/") => {
                (from_extension.map_or("img", |(ext, _)| ext), mime)
            }
            None | Some("application/octet-stream") => from_extension?,
            _ => return None,
        };
        (
            &document.file_id,
            &document.file_unique_id,
            document.file_size,
            extension,
            content_type,
        )
    } else {
        return None;
    };
    let unique_id = unique_id
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let key = format!(
        "{}/{}/{}.{}",
        message.chat.id, message.message_id, unique_id, extension
    );
    Some(NewJob {
        file_id: file_id.clone(),
        object_key: if prefix.is_empty() {
            key
        } else {
            format!("{prefix}/{key}")
        },
        content_type: content_type.into(),
        too_large: size.unwrap_or(0) > MAX_FILE_SIZE,
    })
}

pub fn storage(config: &Config) -> Result<Arc<dyn ObjectStore>> {
    Ok(Arc::new(
        AmazonS3Builder::new()
            .with_endpoint(&config.endpoint)
            .with_region(&config.region)
            .with_bucket_name(&config.bucket)
            .with_access_key_id(&config.access_key)
            .with_secret_access_key(&config.secret_key)
            .with_virtual_hosted_style_request(false)
            .with_allow_http(config.endpoint.starts_with("http://"))
            .build()?,
    ))
}

pub async fn upload_worker(
    database: SharedDatabase,
    telegram: Telegram,
    storage: Arc<dyn ObjectStore>,
) -> Result<()> {
    loop {
        let Some(job) = with_db(&database, |db| db.next_job())? else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let result: Result<()> = async {
            let data = telegram.download(&job.file_id).await?;
            let mut attributes = Attributes::new();
            attributes.insert(Attribute::ContentType, job.content_type.clone().into());
            storage
                .put_opts(
                    &Path::parse(&job.object_key)?,
                    data.into(),
                    PutOptions {
                        attributes,
                        ..Default::default()
                    },
                )
                .await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                with_db(&database, |db| db.complete(job.id))?;
                log::info!("Uploaded {}", job.object_key);
            }
            Err(error) => {
                log::warn!("Upload {} failed: {error:#}", job.object_key);
                with_db(&database, |db| {
                    db.failed_attempt(&job, &format!("{error:#}"))
                })?;
            }
        }
    }
}
