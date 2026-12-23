//! Not in gravecord: the answers to Cordrust's MCP tool calls (`crate::mcp`), read from the stores on the UI thread.
//! Only what the app already holds and the account may see: nothing is fetched and nothing is sent.

use super::Root;
use dc_state::permissions;
use dc_state::{Id, Message};
use gpui::Context;
use serde_json::{Value, json};

/// Ids travel as strings: they do not fit a JSON number exactly.
fn id_text(id: Id) -> String {
    id.to_string()
}

fn id_arg(args: &Value, key: &str) -> Result<Id, String> {
    let value = &args[key];
    value
        .as_str()
        .and_then(|text| text.trim().parse().ok())
        .or_else(|| value.as_u64())
        .ok_or_else(|| format!("{key} must be an id"))
}

fn message_json(message: &Message) -> Value {
    json!({
        "id": id_text(message.id),
        "author": {
            "id": id_text(message.author.id),
            "username": message.author.username,
            "name": message.author.global_name.as_deref().unwrap_or(&message.author.username),
            "bot": message.author.bot,
        },
        "content": message.content,
        "timestamp": message.timestamp.to_rfc3339(),
        "edited": message.edited,
        "reply_to": message.referenced.as_ref().map(|referenced| id_text(referenced.id)),
        "attachments": message.attachments.len(),
        "embeds": message.embeds.len(),
    })
}

impl Root {
    pub(super) fn mcp_call(&mut self, call: crate::mcp::Call, cx: &mut Context<Self>) {
        let result = if !crate::mcp::enabled() {
            Err("MCP is off in Settings > Cordrust > MCP".to_owned())
        } else if crate::plugins::passcode_lock::locked() {
            Err("Cordrust is locked".to_owned())
        } else {
            match call.tool.as_str() {
                "__typing" => self.mcp_typing(&call.args),
                "__send" => self.mcp_send(&call.args),
                tool => self.mcp_answer(tool, &call.args),
            }
        };
        let _ = call.reply.send(result);
        // The settings page lists the calls.
        cx.notify();
    }

    pub(super) fn mcp_connection(&mut self, connected: bool, cx: &mut Context<Self>) {
        if connected {
            self.put_critical_toast(
                "An AI agent connected to Cordrust's MCP. Automating your account can get it banned.".to_owned(),
                cx,
            );
        }
        cx.notify();
    }

    fn mcp_answer(&self, tool: &str, args: &Value) -> Result<Value, String> {
        let stores = &self.stores;
        match tool {
            "whoami" => {
                let me = stores.current_user.as_ref().ok_or("not signed in")?;
                Ok(json!({
                    "id": id_text(me.id),
                    "username": me.username,
                    "name": me.global_name.as_deref().unwrap_or(&me.username),
                }))
            }
            "list_servers" => Ok(json!(
                stores
                    .guilds
                    .iter()
                    .map(|guild| json!({ "id": id_text(guild.id), "name": guild.name }))
                    .collect::<Vec<_>>()
            )),
            "list_channels" => {
                let server = id_arg(args, "server_id")?;
                let guild = stores
                    .guilds
                    .iter()
                    .find(|guild| guild.id == server)
                    .ok_or("unknown server")?;
                let me = stores.me().ok_or("not signed in")?;
                let mut channels: Vec<_> = guild
                    .channels
                    .iter()
                    .filter(|channel| {
                        permissions::can_in_channel(guild, channel, me, permissions::VIEW_CHANNEL)
                    })
                    .collect();
                channels.sort_by_key(|channel| channel.position);
                Ok(json!(
                    channels
                        .iter()
                        .map(|channel| json!({
                            "id": id_text(channel.id),
                            "name": channel.name,
                            "kind": format!("{:?}", channel.kind),
                            "category_id": channel.parent_id.map(id_text),
                            "topic": channel.topic,
                        }))
                        .collect::<Vec<_>>()
                ))
            }
            "list_dms" => {
                if !crate::mcp::dms_allowed() {
                    return Err("direct messages are not allowed in Settings > Cordrust > MCP".to_owned());
                }
                Ok(json!(
                    stores
                        .private_channels
                        .iter()
                        .filter(|channel| !channel.spam && !channel.message_request)
                        .map(|channel| json!({
                            "id": id_text(channel.id),
                            "name": self.private_channel_name(channel),
                            "group": channel.recipients.len() > 1,
                        }))
                        .collect::<Vec<_>>()
                ))
            }
            "read_messages" => {
                let channel = id_arg(args, "channel_id")?;
                let limit = args["limit"]
                    .as_u64()
                    .unwrap_or(20)
                    .clamp(1, crate::mcp::MAX_READ) as usize;
                self.mcp_readable(channel)?;
                let messages = stores.messages.get(&channel).map(Vec::as_slice).unwrap_or(&[]);
                let start = messages.len().saturating_sub(limit);
                let visible: Vec<_> = messages[start..]
                    .iter()
                    .filter(|message| !message.blocked && !message.ignored)
                    .map(message_json)
                    .collect();
                Ok(json!({
                    "messages": visible,
                    "note": if messages.is_empty() {
                        "Nothing is loaded for this channel: it loads when it is opened in Cordrust."
                    } else {
                        ""
                    },
                }))
            }
            "find_member" => {
                let server = id_arg(args, "server_id")?;
                let query = args["query"].as_str().unwrap_or_default().trim().to_lowercase();
                if query.is_empty() {
                    return Err("query is empty".to_owned());
                }
                if !stores.guilds.iter().any(|guild| guild.id == server) {
                    return Err("unknown server".to_owned());
                }
                let found: Vec<Value> = stores
                    .members
                    .of(server)
                    .iter()
                    .filter(|member| {
                        [
                            Some(member.user.username.as_str()),
                            member.user.global_name.as_deref(),
                            member.nick.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|name| name.to_lowercase().contains(&query))
                    })
                    .take(10)
                    .map(|member| {
                        json!({
                            "id": id_text(member.user.id),
                            "username": member.user.username,
                            "name": member.user.global_name.as_deref().unwrap_or(&member.user.username),
                            "nick": member.nick,
                            "bot": member.user.bot,
                        })
                    })
                    .collect();
                Ok(json!({
                    "members": found,
                    "note": if found.is_empty() {
                        "No loaded member matches. Opening the server's member list in Cordrust loads more."
                    } else {
                        ""
                    },
                }))
            }
            "__check" => self.mcp_check(args),
            _ => Err("unknown tool".to_owned()),
        }
    }

    /// Where a send goes and whether it may: `{target, typing_channel, new_dm}`. Nothing is sent.
    fn mcp_check(&self, args: &Value) -> Result<Value, String> {
        let stores = &self.stores;
        let me = stores.current_user.as_ref().ok_or("not signed in")?.id;
        match args["tool"].as_str() {
            Some("send_message") => {
                let channel = id_arg(args, "channel_id")?;
                if stores.private_channels.iter().any(|dm| dm.id == channel) {
                    if !crate::mcp::dms_allowed() {
                        return Err("direct messages are not allowed in Settings > Cordrust > MCP".to_owned());
                    }
                } else {
                    let permissions = stores.me().ok_or("not signed in")?;
                    let allowed = stores.guilds.iter().any(|guild| {
                        guild.channels.iter().any(|known| {
                            known.id == channel
                                && permissions::can_in_channel(
                                    guild,
                                    known,
                                    permissions,
                                    permissions::VIEW_CHANNEL | permissions::SEND_MESSAGES,
                                )
                        })
                    });
                    if !allowed {
                        return Err("unknown channel, or one the account cannot send to".to_owned());
                    }
                }
                if let Some((rate, bypass)) = self.slowmode_channel(channel)
                    && self.slowmode.is_channel_on_cooldown(
                        channel,
                        dc_state::slowmode::Kind::SendMessage,
                        rate,
                        bypass,
                    )
                {
                    return Err("the channel's slowmode is still running".to_owned());
                }
                Ok(json!({ "target": format!("channel:{channel}"), "typing_channel": id_text(channel), "new_dm": false }))
            }
            Some("send_dm") => {
                if !crate::mcp::dms_allowed() {
                    return Err("direct messages are not allowed in Settings > Cordrust > MCP".to_owned());
                }
                let user = id_arg(args, "user_id")?;
                if user == me {
                    return Err("that is the signed-in account".to_owned());
                }
                let existing = self.dm_channel_for_user(user);
                let shares_server = stores
                    .guilds
                    .iter()
                    .any(|guild| stores.members.get(guild.id, user).is_some());
                if existing.is_none() && !shares_server {
                    return Err(
                        "no DM with this user, and no loaded server member: DMs go only to people who share a server"
                            .to_owned(),
                    );
                }
                if stores
                    .guilds
                    .iter()
                    .find_map(|guild| stores.members.get(guild.id, user))
                    .is_some_and(|member| member.user.bot)
                {
                    return Err("agents do not DM bots".to_owned());
                }
                Ok(json!({
                    "target": format!("user:{user}"),
                    "typing_channel": existing.map(id_text),
                    "new_dm": existing.is_none(),
                }))
            }
            _ => Err("not a send".to_owned()),
        }
    }

    fn mcp_typing(&mut self, args: &Value) -> Result<Value, String> {
        let channel = id_arg(args, "channel_id")?;
        let _ = self.requests.send(crate::net::Request::Typing { channel });
        Ok(json!({}))
    }

    /// The send itself, checked again (the destination may have changed while typing), the way the composer sends.
    fn mcp_send(&mut self, args: &Value) -> Result<Value, String> {
        let checked = self.mcp_check(args)?;
        let content = args["content"].as_str().unwrap_or_default().to_owned();
        match args["tool"].as_str() {
            Some("send_dm") => {
                let user = id_arg(args, "user_id")?;
                self.send_person_dm(user, content, false);
                Ok(json!({ "status": if checked["new_dm"] == true { "opening the DM and sending" } else { "sent" } }))
            }
            _ => {
                let channel = id_arg(args, "channel_id")?;
                self.start_local_text(channel, content);
                Ok(json!({ "status": "sent" }))
            }
        }
    }

    /// Whether the account may read `channel`: a server channel it can see and read the history of, or a DM when DMs
    /// are allowed.
    fn mcp_readable(&self, channel: Id) -> Result<(), String> {
        let stores = &self.stores;
        if stores.private_channels.iter().any(|dm| dm.id == channel) {
            return if crate::mcp::dms_allowed() {
                Ok(())
            } else {
                Err("direct messages are not allowed in Settings > Cordrust > MCP".to_owned())
            };
        }
        let me = stores.me().ok_or("not signed in")?;
        let readable = stores.guilds.iter().any(|guild| {
            guild.channels.iter().any(|known| {
                known.id == channel
                    && permissions::can_in_channel(
                        guild,
                        known,
                        me,
                        permissions::VIEW_CHANNEL | permissions::READ_MESSAGE_HISTORY,
                    )
            })
        });
        if readable {
            Ok(())
        } else {
            Err("unknown channel, or one the account cannot read".to_owned())
        }
    }
}
