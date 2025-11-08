mod archive;
mod config;
mod db;
mod telegram;

use anyhow::{Context, Result, ensure};
use archive::{SharedDatabase, image_job, with_db};
use config::Config;
use db::Database;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use telegram::{Chat, Message, Telegram, User};

const HELP: &str = "Images from subscribed channels are saved to Garage S3.\n\n\
/stalk @channel — subscribe (or use a numeric -100… channel ID)\n\
/unstalk @channel — unsubscribe (or use its saved numeric ID)\n\
/channels — list subscriptions\n\
/storage — show S3 destination\n\
/status — show upload counts and recent errors\n\
/retry — retry outstanding uploads now\n\
/cancel — cancel channel input\n\
/help — show this message\n\n\
Add the bot to each channel first. Only new posts received while subscribed can be archived; channel history is unavailable.";

#[tokio::main]
async fn main() -> Result<()> {
    pretty_env_logger::formatted_builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();
    let config = Config::from_env()?;
    let database = Arc::new(Mutex::new(Database::open(&config.database)?));
    let storage = archive::storage(&config)?;
    let telegram = Telegram::new(config.token.clone())?;
    let me: User = telegram
        .call("getMe", json!({}))
        .await
        .context("Cannot authenticate Telegram bot")?;
    let webhook: Value = telegram.call("getWebhookInfo", json!({})).await?;
    ensure!(
        webhook["url"].as_str().unwrap_or_default().is_empty(),
        "This bot has a webhook configured. Remove it with deleteWebhook before using long polling."
    );
    log::info!(
        "Starting @{}; destination s3://{}/{}",
        me.username.as_deref().unwrap_or("unknown"),
        config.bucket,
        config.prefix
    );
    tokio::select! {
        result = poll(&telegram, &database, &config, &me) => result,
        result = archive::upload_worker(database.clone(), telegram.clone(), storage) => result,
        result = shutdown() => {
            result?;
            log::info!("Shutting down; unfinished uploads remain queued");
            Ok(())
        }
    }
}

async fn poll(
    telegram: &Telegram,
    database: &SharedDatabase,
    config: &Config,
    me: &User,
) -> Result<()> {
    let mut awaiting_channel = HashSet::new();
    loop {
        let offset = with_db(database, |db| db.offset())?;
        let updates = match telegram.updates(offset).await {
            Ok(updates) => updates,
            Err(error) => {
                log::warn!("Telegram polling failed: {error:#}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        for update in updates {
            let mut channel_id = 0;
            let mut job = None;
            if let Some(message) = update.channel_post.or(update.edited_channel_post) {
                channel_id = message.chat.id;
                if with_db(database, |db| db.subscribed(channel_id))? {
                    job = image_job(&message, &config.prefix);
                    if let Some(job) = &job {
                        log::info!(
                            "Queued {}{}",
                            job.object_key,
                            if job.too_large {
                                " (too large for Telegram download)"
                            } else {
                                ""
                            }
                        );
                    }
                }
            } else if let Some(message) = update.message {
                handle_message(
                    telegram,
                    database,
                    config,
                    me,
                    &mut awaiting_channel,
                    message,
                )
                .await?;
            }
            with_db(database, |db| {
                db.record_update(update.update_id + 1, channel_id, job)
            })?;
        }
    }
}

async fn handle_message(
    telegram: &Telegram,
    database: &SharedDatabase,
    config: &Config,
    me: &User,
    awaiting_channel: &mut HashSet<i64>,
    message: Message,
) -> Result<()> {
    if message.chat.kind != "private"
        || !message
            .from
            .as_ref()
            .is_some_and(|user| config.owner_ids.contains(&user.id))
    {
        return Ok(());
    }
    let Some(text) = message.text.as_deref().map(str::trim) else {
        return Ok(());
    };
    let chat_id = message.chat.id;
    let mut parts = text.split_whitespace();
    let first = parts.next().unwrap_or_default();
    let (command, addressed_to) = first.split_once('@').unwrap_or((first, ""));
    if first.starts_with('/')
        && !addressed_to.is_empty()
        && !me
            .username
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(addressed_to))
    {
        return Ok(());
    }
    let target = parts.collect::<Vec<_>>().join(" ");
    let response = match command {
        "/help" | "/start" => HELP.into(),
        "/cancel" => {
            awaiting_channel.remove(&chat_id);
            "Channel input cancelled.".into()
        }
        "/stalk" if target.is_empty() => {
            awaiting_channel.insert(chat_id);
            "Send the channel's @username or numeric -100… ID. Add this bot to the channel first. Use /cancel to stop.".into()
        }
        "/stalk" => {
            awaiting_channel.remove(&chat_id);
            subscribe_reply(telegram, database, me.id, &target).await?
        }
        "/unstalk" if target.is_empty() => "Usage: /unstalk @channel or /unstalk -100…".into(),
        "/unstalk" => {
            if with_db(database, |db| db.unsubscribe(&target))? {
                "Unsubscribed. Images already queued will still upload; existing S3 objects are kept.".into()
            } else {
                "Channel is not subscribed. Use /channels to see saved IDs.".into()
            }
        }
        "/channels" => with_db(database, |db| db.channels())?,
        "/storage" => format!(
            "Endpoint: {}\nRegion: {}\nDestination: s3://{}/{}\nStorage is configured through environment variables.",
            config.endpoint, config.region, config.bucket, config.prefix
        ),
        "/status" => with_db(database, |db| db.status())?,
        "/retry" => format!(
            "Queued {} outstanding uploads for retry.",
            with_db(database, |db| db.retry())?
        ),
        _ if !text.starts_with('/') && awaiting_channel.contains(&chat_id) => {
            let reply = subscribe_reply(telegram, database, me.id, text).await?;
            if reply.starts_with("Subscribed") {
                awaiting_channel.remove(&chat_id);
            }
            reply
        }
        _ => "Use /help to see commands.".into(),
    };
    if let Err(error) = telegram.send(chat_id, &response).await {
        log::warn!("Cannot send command reply to {chat_id}: {error:#}");
    }
    Ok(())
}

async fn subscribe_reply(
    telegram: &Telegram,
    database: &SharedDatabase,
    bot_id: i64,
    target: &str,
) -> Result<String> {
    let recipient = if let Ok(id) = target.parse::<i64>() {
        if id >= 0 {
            return Ok("Channel IDs must be negative; use /stalk -100…".into());
        }
        json!(id)
    } else if target.starts_with('@')
        && target.len() > 1
        && target[1..]
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        json!(target)
    } else {
        return Ok("Use an @channel username or a numeric -100… channel ID.".into());
    };
    let chat = match telegram
        .call::<Chat>("getChat", json!({"chat_id": recipient}))
        .await
    {
        Ok(chat) => chat,
        Err(error) => {
            return Ok(format!(
                "Cannot find that channel. Add the bot first and check the ID.\n{error}"
            ));
        }
    };
    if chat.kind != "channel" {
        return Ok("That chat is not a Telegram channel.".into());
    }
    let member = match telegram
        .call::<Value>(
            "getChatMember",
            json!({"chat_id": chat.id, "user_id": bot_id}),
        )
        .await
    {
        Ok(member) => member,
        Err(error) => {
            return Ok(format!(
                "Cannot check channel membership. Add the bot first.\n{error}"
            ));
        }
    };
    if !matches!(
        member["status"].as_str(),
        Some("administrator" | "creator" | "member")
    ) {
        return Ok("Add the bot to the channel before subscribing.".into());
    }
    let title = chat.title.as_deref().unwrap_or(target);
    with_db(database, |db| {
        db.subscribe(chat.id, title, chat.username.as_deref())
    })?;
    Ok(format!(
        "Subscribed to {title} ({}). New photos and image documents will upload to S3.",
        chat.id
    ))
}

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
