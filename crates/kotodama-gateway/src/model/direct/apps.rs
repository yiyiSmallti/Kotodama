//! Local navigation for a completed request. Only the user's current
//! command supplies the name. The model never gets an application catalog.
pub(crate) mod search;
use super::early_nav::command::{request, take};
use super::{at_least, context, ModelOutput, Outcome, Phase, Reply, Session, FRAME_TIMEOUT};
use kotodama_proto::{ActionResult, ActionStatus, MacApp};

pub(crate) const ID: &str = "direct-check-open-";

#[derive(Debug, PartialEq)]
pub(crate) struct Command {
    pub(crate) app: MacApp,
    pub(super) more: bool,
}

// Don't split a multiword display name at spaces. Quoting lets a name
// contain a conjunction that would normally begin the next instruction.
fn object(rest: &str) -> Option<(&str, &str)> {
    for (start, end) in [('「', '」'), ('“', '”'), ('"', '"')] {
        if let Some(quoted) = rest.strip_prefix(start) {
            let (name, tail) = quoted.split_once(end)?;
            return Some((name, tail));
        }
    }
    let normalized = rest.to_ascii_lowercase();
    let split = [
        "，",
        ",",
        "。",
        "然后",
        "然後",
        "接着",
        "接著",
        "并打开",
        "并查看",
        "并搜索",
        "看看",
        "看一下",
        "帮我",
        "幫我",
        "搜索",
        "查一下",
        "查看",
        " and ",
        " then ",
        " to ",
    ]
    .into_iter()
    .filter_map(|sep| normalized.find(sep))
    .filter(|i| *i > 0)
    .min()
    .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(split);
    Some((name.trim_end(), tail))
}

// Only plain hostnames here. A reverse-DNS bundle identifier can always
// be supplied explicitly as an app, including when it has two components.
fn web_target(name: &str) -> bool {
    if [
        "站",
        "官网",
        "官網",
        "网页",
        "網頁",
        "网页版",
        "網頁版",
        " website",
        " homepage",
    ]
    .iter()
    .any(|s| name.ends_with(s))
    {
        return true;
    }
    let host = name.strip_prefix("www.").unwrap_or(name);
    host.split_once('.').is_some_and(|(domain, tld)| {
        !domain.is_empty()
            && domain
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && tld.len() >= 2
            && tld.bytes().all(|c| c.is_ascii_alphabetic())
    })
}

fn screen_object(name: &str) -> bool {
    [
        "这个",
        "那个",
        "此处",
        "当前",
        "上一个",
        "下一个",
        "刚才",
        "一张",
        "一个",
        "一份",
        "选中",
        "this ",
        "that ",
        "next ",
        "previous ",
        "a ",
        "an ",
    ]
    .iter()
    .any(|w| name.starts_with(w))
        || [
            "按钮",
            "标签页",
            "选项卡",
            "页面",
            "链接",
            "文件",
            "目录",
            "文件夹",
            "文档",
            "菜单",
            "面板",
            "详情",
            "主页",
            "表单",
            "窗口",
            "列表",
            "弹窗",
            "对话框",
            "设置页",
            " button",
            " menu",
            " panel",
            " tab",
            " link",
            " file",
            " folder",
            " page",
            " window",
            " dialog",
        ]
        .iter()
        .any(|w| name.ends_with(w))
        || matches!(
            name,
            "设置"
                | "网站"
                | "网页"
                | "settings"
                | "dock"
                | "app"
                | "下一页"
                | "上一页"
                | "menu"
                | "page"
                | "link"
                | "file"
                | "folder"
                | "tab"
                | "window"
                | "dialog"
                | "details"
        )
}

pub(crate) fn parse(text: &str) -> Option<Command> {
    let text = text.trim();
    if text.len() > 2048
        || text.contains(char::is_control)
        || text.contains(['?', '？'])
        || context::action_on_hold(text)
        || context::guidance(text)
    {
        return None;
    }
    let text = request(text.trim_end_matches(['。', '！', '!', '.']).trim_end());
    let launch = take(text, &["启动", "啟動", "launch"]);
    let rest = launch.or_else(|| {
        take(
            text,
            &["打开", "打開", "切换到", "切換到", "open", "switch to"],
        )
    })?;
    let rest = take(rest, &["一下", "the"]).unwrap_or(rest);
    let named = take(
        rest,
        &[
            "应用程序",
            "應用程式",
            "应用",
            "應用",
            "软件",
            "app",
            "application",
            "bundle id",
        ],
    );
    let rest = named.unwrap_or(rest);
    let normalized = rest.to_ascii_lowercase();
    if [
        "不要",
        "别打开",
        "取消",
        "改成",
        "还是",
        "或者",
        "如果",
        "是否",
        "怎么",
        "如何",
        " do not ",
        " don't ",
        " instead",
        " or ",
        " if ",
        " unless ",
    ]
    .iter()
    .any(|w| normalized.contains(w))
    {
        return None;
    }
    let (name, tail) = object(rest)?;
    let tail = tail.trim_matches(['，', ',', '。', ' ']);
    if tail.starts_with(['不', '别']) {
        return None;
    }
    let normalized_name = name.to_ascii_lowercase();
    let suffix = ["应用程序", "應用程式", "应用", "應用", "软件", " app"]
        .iter()
        .find_map(|s| normalized_name.strip_suffix(s).map(|n| &name[..n.len()]));
    // An explicit application name or bundle ID can itself end in ".app".
    let explicit = named.is_some() || suffix.is_some() || launch.is_some();
    let file_stem = (!explicit && name.matches('.').count() == 1)
        .then(|| name.strip_suffix(".app"))
        .flatten();
    let name = suffix.or(file_stem).unwrap_or(name).trim_end();
    let lower = name.to_ascii_lowercase();
    let explicit = explicit || file_stem.is_some();
    if !MacApp::valid_name(name) || !explicit && screen_object(&lower) {
        return None;
    }
    let browser = matches!(
        lower.as_str(),
        "browser" | "default browser" | "默认浏览器" | "浏览器" | "瀏覽器" | "預設瀏覽器"
    );
    let web = !explicit && web_target(&lower);
    Some(Command {
        app: if browser || web {
            MacApp::DefaultBrowser
        } else {
            MacApp::Installed(name.into())
        },
        more: web || !tail.is_empty(),
    })
}

pub(super) fn problem(result: &ActionResult, acknowledged: bool) -> Option<&'static str> {
    match result.status {
        ActionStatus::Failed => Some(match result.error.as_deref() {
            Some("application did not come to the foreground") => {
                "已发出启动请求，但没有确认应用切到前台，已停手。请检查窗口。"
            }
            Some("ambiguous installed application") => {
                "有多个同名应用。请用完整应用名或应用的 Bundle ID 指定一个。"
            }
            Some("no matching installed application") => {
                "本机没有找到匹配的应用。请提供安装时的完整名称，或说明要打开哪个网站。"
            }
            _ => "系统未能打开应用，请检查应用是否已安装。",
        }),
        ActionStatus::Stale => {
            Some("启动前画面或输入状态已变化，未继续操作。请重新指定要打开的应用。")
        }
        ActionStatus::Done if !acknowledged => {
            Some("未能确认应用启动后的画面，已停手。请检查结果。")
        }
        _ => None,
    }
}

impl Session {
    pub(super) fn launch_if_ready(&mut self, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let focus = self.search == search::Search::Browser;
        if (self.opening.is_none() && !focus) || !matches!(self.phase, Phase::NeedFrame(_)) {
            return Ok(());
        }
        if !self.app_lookup
            || !self.strict_frame
            || self.teaching
            || self.dialogue.guidance
            || self.steps != u32::from(focus)
            || self.speech.speaking()
        {
            self.opening = None;
            self.search = Default::default();
            return Ok(());
        }
        self.take_latest();
        let Some((image, arrived)) = self.latest.as_ref() else {
            return Ok(());
        };
        if arrived.elapsed() > FRAME_TIMEOUT
            || self.min_seq.is_some_and(|min| !at_least(image.seq, min))
        {
            return Ok(());
        }
        // A confirmed browser and an explicit web search can use the
        // standard location shortcut. Never infer a text field from pixels
        // or send query text here. The model sees the post-focus frame.
        let reply = if focus {
            Reply::focus_location()
        } else {
            Reply::open_app(self.opening.as_ref().unwrap().app.clone())
        };
        self.emit_reply(image.seq, reply, true, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_first_clause_only() {
        for (text, name, more) in [
            ("请帮我打开微信", "微信", false),
            ("請 幫我 打 開 日 曆", "日 曆", false),
            ("打开 com.example.Editor", "com.example.Editor", false),
            ("打开应用 Cool.App", "Cool.App", false),
            (
                "open \"Scan and Sign\" then read the title",
                "Scan and Sign",
                true,
            ),
            ("打开 Zed - Preview", "Zed - Preview", false),
            ("启动应用 FreeCAD", "FreeCAD", false),
            ("打开音乐 看一下播放列表", "音乐", true),
            (
                "Open Visual Studio Code and check the sidebar",
                "Visual Studio Code",
                true,
            ),
            ("切换到「文字编辑」", "文字编辑", false),
            ("打开 MyTool.app", "MyTool", false),
            ("launch example.org.Editor", "example.org.Editor", false),
        ] {
            assert_eq!(
                parse(text),
                Some(Command {
                    app: MacApp::Installed(name.into()),
                    more
                }),
                "{text}"
            );
        }
        assert_eq!(parse("打开默认浏览器").unwrap().app, MacApp::DefaultBrowser);
        assert_eq!(
            parse("打开图书馆网站，然后找开放时间").unwrap(),
            Command {
                app: MacApp::DefaultBrowser,
                more: true
            }
        );
        for s in [
            "打开设置按钮",
            "打开一张表格",
            "打开文件夹",
            "打开日历，等我确认后再操作",
            "open the menu",
            "open a message",
            "打开终端\n查看目录",
            "打开音乐，别启动了",
            "打开链接",
            "打开这个文件",
            "请告诉我怎么打开日历",
            "别打开终端",
            "打开菜单",
            "open the next tab",
            "Open Mail --args",
            "打开 /tmp/MyApp.app",
            "打开 foo; id",
            "打开微信，取消",
            "打开微信还是日历",
            "打开日历？",
            "Open https://example.org",
            "打开日历，然后不要打开微信",
        ] {
            assert!(parse(s).is_none(), "{s}");
        }
    }
}
