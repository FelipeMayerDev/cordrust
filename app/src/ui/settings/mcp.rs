//! Not in gravecord: Settings > Cordrust > MCP, which turns Cordrust's MCP server (`crate::mcp`) on and off, warns
//! that automating the account can get it banned, and gives the configuration an agent needs and the calls it made.

use super::tester::{heading, row, subtle};
use super::{ButtonKind, button, color, divider};
use crate::ui::Root;
use gpui::{AnyElement, ClipboardItem, Context, FontWeight, SharedString, div, prelude::*, px};

const BAN_WARNING: &str = "Automating a user account breaks Discord's Terms of Service. Discord can ban the \
                           account permanently, and nothing here prevents that. Turn MCP on only if you accept the risk.";

impl Root {
    pub(super) fn mcp_page(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let on = crate::mcp::enabled();
        let warning = div()
            .p(px(12.))
            .rounded(px(8.))
            .border_1()
            .border_color(color(if on { "--status-danger" } else { "--status-warning" }))
            .bg(color("--background-mod-subtle"))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(14.))
                    .line_height(px(18.))
                    .font_weight(FontWeight(600.))
                    .text_color(color(if on { "--text-feedback-critical" } else { "--text-strong" }))
                    .child(if on { "MCP is on: your account can be banned" } else { "Your account can be banned" }),
            )
            .child(subtle(BAN_WARNING))
            .into_any_element();

        let dms = self.settings_stop(
            super::render::plain_switch(
                "mcp-dms".into(),
                crate::mcp::dms_allowed(),
                |_, on| crate::mcp::set_dms_allowed(on),
                cx,
            ),
            "mcp-dms",
            16.,
            cx,
        );

        let enable = super::render::plain_switch_with(
            "mcp-enabled".into(),
            on,
            false,
            |this, on, cx| {
                crate::mcp::set_enabled(on);
                if on {
                    this.put_critical_toast(
                        "MCP is on. Automating your account breaks Discord's terms and can get it banned.".to_owned(),
                        cx,
                    );
                }
            },
            cx,
        );
        let mut sections = vec![
            heading("MCP"),
            subtle(
                "Lets an AI agent such as Claude Code or Claude Desktop use your account through Cordrust. It reads \
                 what Cordrust has loaded (servers, channels, members and the messages you have open) and sends \
                 messages as you: it shows typing first and keeps to a person's pace (4 a minute, 100 a day, 5 \
                 seconds apart in a channel, no @everyone).",
            )
            .into_any_element(),
            div().h(px(16.)).into_any_element(),
            warning,
            div().h(px(24.)).into_any_element(),
            row("Enable MCP", "Off by default. Turning it off closes every agent at once.", vec![enable.into_any_element()]),
            div().h(px(24.)).into_any_element(),
            row(
                "Allow direct messages",
                "Lets agents read your DMs and send DMs, also to people who share a server with you (3 new ones an hour, 10 a day). Off: only servers.",
                vec![dms.into_any_element()],
            ),
        ];

        if on {
            let agents = crate::mcp::connected();
            let status = match agents {
                0 => "Waiting for an agent.".to_owned(),
                1 => "1 agent connected.".to_owned(),
                n => format!("{n} agents connected."),
            };
            let config = crate::mcp::client_config();
            let copy = self
                .settings_stop(
                    div()
                        .id("mcp-copy-config")
                        .rounded(px(8.))
                        .child(button("mcp-copy-config-button", "Copy", ButtonKind::Primary)),
                    "mcp-copy-config",
                    8.,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(crate::mcp::client_config()));
                    this.put_app_toast("Copied!".to_owned(), true, cx);
                }));
            let regenerate = self
                .settings_stop(
                    div()
                        .id("mcp-regenerate")
                        .rounded(px(8.))
                        .child(button("mcp-regenerate-button", "New Token", ButtonKind::Secondary)),
                    "mcp-regenerate",
                    8.,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    crate::mcp::regenerate_token();
                    this.put_app_toast("New token: agents need the new configuration.".to_owned(), true, cx);
                    cx.notify();
                }));
            sections.push(divider());
            sections.push(row("Connection", status, Vec::new()));
            sections.push(div().h(px(24.)).into_any_element());
            sections.push(row(
                "Agent configuration",
                "Add this to your agent's MCP servers (for Claude Code, .mcp.json or `claude mcp add-json`). It holds \
                 your token: keep it private.",
                vec![copy.into_any_element(), regenerate.into_any_element()],
            ));
            sections.push(
                div()
                    .mt(px(12.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(color("--background-base-lowest"))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .font_family("monospace")
                    .text_color(color("--text-default"))
                    .child(SharedString::from(config))
                    .into_any_element(),
            );
        }

        let audit = crate::mcp::audit();
        sections.push(divider());
        sections.push(row(
            "Activity",
            if audit.is_empty() {
                "Nothing yet. Every connection and call is listed here and kept in mcp-audit.log."
            } else {
                "The newest first; every connection and call is also kept in mcp-audit.log."
            },
            Vec::new(),
        ));
        sections.push(
            div()
                .mt(px(8.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(audit.into_iter().take(30).map(|entry| {
                    div()
                        .flex()
                        .gap(px(12.))
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .child(
                            div()
                                .flex_none()
                                .text_color(color("--text-muted"))
                                .child(entry.at.format("%H:%M:%S").to_string()),
                        )
                        .child(div().flex_none().text_color(color("--text-strong")).child(entry.tool))
                        .child(div().text_color(color("--text-subtle")).child(entry.outcome))
                }))
                .into_any_element(),
        );
        sections
    }

}
