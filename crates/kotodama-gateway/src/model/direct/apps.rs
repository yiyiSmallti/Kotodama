//! Local navigation for a completed request. Only the user's current
//! command supplies the name. The model never gets an application catalog.
pub(crate) mod search;
use super::early_nav::command::{request, take};
use super::{at_least, context, ModelOutput, Outcome, Phase, Reply, Session, FRAME_TIMEOUT};
use kotodama_proto::{ActionResult, ActionStatus, MacApp};

pub(crate) const ID: &str = "direct-check-open-";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Command {
    pub(crate) app: MacApp,
    pub(super) more: bool,
    // The user named a service, not necessarily an installed application.
    allow_web: bool,
    pub(super) optional: bool,
    refreshed: bool,
    pub(super) min_seq: Option<u32>,
    pub(super) attempts: u32,
}

impl Command {
    fn new(app: MacApp, more: bool) -> Self {
        Self {
            app,
            more,
            allow_web: false,
            optional: false,
            refreshed: false,
            min_seq: None,
            attempts: 0,
        }
    }

    // Only these receipts prove that the native opener was never invoked.
    // Both the direct worker and the dispatch gate enforce the same transition.
    pub(crate) fn next(&self, frame: u32, result: &ActionResult) -> Option<Self> {
        let after = result.after_frame_seq?;
        if !at_least(after, frame.wrapping_add(1)) {
            return None;
        }
        let mut next = self.clone();
        match (result.status, result.error.as_deref()) {
            (ActionStatus::Failed, Some("no matching installed application"))
                if self.allow_web && matches!(self.app, MacApp::Installed(_)) =>
            {
                next.app = MacApp::DefaultBrowser;
                next.allow_web = false;
                // Both gates verified the exact failure and the original
                // public lookup. Opening a blank browser needs no model turn.
                next.optional = false;
            }
            (
                ActionStatus::Stale,
                Some("capture predates text submission" | "screen changed before strict action"),
            ) if !self.refreshed => {
                next.refreshed = true;
                next.optional = false;
            }
            _ => return None,
        }
        next.min_seq = Some(after);
        next.attempts += 1;
        Some(next)
    }

    pub(crate) fn accepts(&self, frame: u32) -> bool {
        self.min_seq.is_none_or(|min| at_least(frame, min))
    }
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
        "查询",
        "浏览",
        "查找",
        " and ",
        " then ",
        " to ",
    ]
    .into_iter()
    .filter_map(|sep| normalized.find(sep))
    .filter(|i| *i > 0 && !normalized[*i..].starts_with("浏览器"))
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
            "输入框",
            "文本框",
            "编辑框",
            "地址栏",
            "搜索栏",
            "搜索框",
            "查找框",
            "工具栏",
            "侧边栏",
            "对话栏",
            " field",
            " text box",
            " search box",
            " address bar",
            " toolbar",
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

// A locative clause can explicitly identify an application just like
// "open". Require a delimiter and a following task. Never turn a path,
// a web host, a desktop object or an ambiguous list into a launch.
fn in_app(text: &str) -> Option<(&str, &str)> {
    let (name, task) = if let Some(rest) = take(text, &["在", "到"]) {
        ["的《", "里的", "中的", "里", "裡", "中", "内", "內"]
            .into_iter()
            .filter_map(|sep| rest.split_once(sep))
            .filter(|(n, _)| !n.trim().is_empty())
            .min_by_key(|(n, _)| n.len())?
    } else {
        take(text, &["in"])?.split_once(',')?
    };
    let name = name.trim();
    let task = task.trim_start_matches(['，', ',', ' ']);
    let lower = name.to_ascii_lowercase();
    if task.is_empty()
        || task.starts_with(['别', '不', '没'])
        || name.contains(['或', '和', '、', '，', ',', '。', '的', '《', '》'])
        || [
            " and ", " or ", "my ", "the ", "your ", "当前", "桌面", "屏幕", "文稿", "本地",
            "这里", "现在", "最近", "电脑", "系统", "菜单", "窗口", "应用", "网页",
        ]
        .iter()
        .any(|s| lower.contains(s))
        || [
            "here",
            "there",
            "it",
            "front",
            "foreground",
            "background",
            "place",
            "this",
            "desktop",
            "screen",
        ]
        .contains(&lower.as_str())
        || web_target(name)
        || screen_object(&lower)
        || !MacApp::valid_name(name)
    {
        return None;
    }
    Some((name, task))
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
    // "Use <name> to ..." authorizes one specific tool, but leaves the
    // decision to use it to the model. No arbitrary system path or name.
    if take(
        text,
        &[
            "用户", "用戶", "用来", "用于", "用法", "用量", "用时", "用的",
        ],
    )
    .is_some()
    {
        return None;
    }
    let via = take(text, &["使用", "用", "use", "using"]);
    let launch = take(text, &["启动", "啟動", "launch"]);
    let open = take(text, &["打开", "打開", "open"]);
    let location = in_app(text);
    let rest = launch
        .or(open)
        .or(via)
        .or(location.map(|_| text))
        .or_else(|| take(text, &["切换到", "切換到", "switch to"]))?;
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
    let (name, tail) = location.or_else(|| object(rest))?;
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
    if via.is_some() && tail.is_empty() {
        return None;
    }
    let mut command = Command::new(
        if browser || web {
            MacApp::DefaultBrowser
        } else {
            MacApp::Installed(name.into())
        },
        web || !tail.is_empty(),
    );
    let purpose = take(
        tail,
        &[
            "然后", "然後", "接着", "并", "and then", "and", "then", "to",
        ],
    )
    .unwrap_or(tail);
    command.optional = via.is_some();
    command.allow_web = (open.is_some() || via.is_some())
        && !explicit
        && !web
        && !browser
        && !name.contains('.')
        && ![
            "个人",
            "私人",
            "私有",
            "私密",
            "账号",
            "账户",
            "聊天",
            "消息",
            "邮件",
            "通讯录",
            "联系人",
            "网盘",
            "剪贴板",
            "文件",
            "我的",
            "不要",
            "不许",
            "只能",
            "内网",
            "private",
            "my ",
            "personal",
            "inbox",
            "mail",
            "messages",
            "contacts",
            "account",
            "files",
            "intranet",
            "never",
            "do not",
            "don't",
            "only ",
            "本地",
            "本机",
            "离线",
            "不联网",
            "不使用",
            "客户端",
            "只在",
            "仅在",
            "禁止",
            "别用",
            "offline",
            "local only",
            "locally",
            "on my mac",
            "no web",
            "without",
            "no browser",
            "desktop only",
        ]
        .iter()
        .any(|word| normalized.contains(word))
        && take(
            purpose,
            &[
                "查看",
                "看看",
                "看一下",
                "浏览",
                "查询",
                "查一下",
                "查找",
                "搜索",
                "browse",
                "look up",
                "search",
                "read",
                "view",
                "find",
            ],
        )
        .is_some_and(|target| !target.is_empty())
        && !context::private(text)
        && !crate::safety::review_goal(&text.to_ascii_lowercase());
    Some(command)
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
        ActionStatus::Stale
            if result.error.as_deref() == Some(kotodama_proto::ACTION_TARGET_BUSY) =>
        {
            Some("检测到新的键盘或鼠标操作，已让出控制，未切换应用。")
        }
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
    // Resolve from the original request again. A provider never supplies
    // a hostname or additional search terms for the first public lookup.
    pub(super) fn lookup_name(&self) -> Option<String> {
        if !self.tools.missing
            || !self.app_lookup
            || !self.strict_frame
            || self.search != search::Search::Focus
            || self.tools.browser
            || !self.dialogue.standalone_request()
        {
            return None;
        }
        let cmd = parse(self.dialogue.latest_request())?;
        match cmd.app {
            MacApp::Installed(name) if cmd.allow_web => Some(name),
            _ => None,
        }
    }

    pub(super) fn launch_if_ready(&mut self, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let focus = self.search == search::Search::Browser;
        if (self.opening.is_none() && !focus) || !matches!(self.phase, Phase::NeedFrame(_)) {
            return Ok(());
        }
        if !self.app_lookup
            || !self.strict_frame
            || self.teaching
            || self.dialogue.guidance
            || focus && (!self.tools.browser || self.opening.is_some())
            || !focus
                && self
                    .opening
                    .as_ref()
                    .is_some_and(|c| self.steps != c.attempts)
            || self.speech.speaking()
        {
            self.opening = None;
            self.search = Default::default();
            return Ok(());
        }
        if self.opening.as_ref().is_some_and(|c| c.optional) {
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
    fn a_location_can_name_an_app_but_never_a_path_or_a_referent() {
        for text in [
            "请在写作板的《稿件》里核对长度",
            "在写作板中核对文稿",
            "In Sample Editor, check the paragraph",
        ] {
            let cmd = parse(text).unwrap_or_else(|| panic!("{text}"));
            assert!(matches!(cmd.app, MacApp::Installed(_)) && cmd.more && !cmd.allow_web);
        }
        for text in [
            "在当前窗口里查找文字",
            "在文件夹内搜索",
            "在输入框里填写名称",
            "在搜索框里查找条目",
            "In search field, type a title",
            "在 /tmp/etc 里查看",
            "在甲或乙中查看",
            "在 foo.com 中查看",
            "请在页面中查看",
            "In this window, look for text",
            "在应用里查看",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
    #[test]
    fn a_missing_application_is_not_general_browser_permission() {
        let mut result = ActionResult {
            action_id: "x".into(),
            status: ActionStatus::Failed,
            after_frame_seq: Some(5),
            ts_us: 1,
            error: Some("no matching installed application".into()),
        };
        for goal in [
            "打开应用资料馆，查看目录",
            "打开资料馆，查看本机内容",
            "打开资料馆，查看我的消息",
            "打开资料馆，查找内部文件",
            "open Gallery and read my account",
            "打开资料馆，查看离线目录",
            "打开资料馆，查看目录然后付款",
            "open Gallery and read local only files",
            "open Gallery and browse offline",
            "打开资料馆",
            "打开资料馆，发送消息",
            "用户打开资料馆，查看目录",
        ] {
            assert!(
                parse(goal).is_none_or(|c| c.next(4, &result).is_none()),
                "{goal}"
            );
        }
        let cmd = parse("打开资料馆，查看展览").unwrap();
        assert!(cmd.next(4, &result).is_some());
        assert!(cmd.next(5, &result).is_none());
        result.error = Some("ambiguous installed application".into());
        assert!(cmd.next(4, &result).is_none());
        result.status = ActionStatus::Stale;
        result.error = Some(kotodama_proto::ACTION_TARGET_BUSY.into());
        assert!(cmd.next(4, &result).is_none());
        result.error = Some("capture predates text submission".into());
        let next = cmd.next(4, &result).unwrap();
        result.after_frame_seq = Some(6);
        assert!(next.next(5, &result).is_none());
        assert!(!next.accepts(4) && next.accepts(5));
    }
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
            let cmd = parse(text).unwrap();
            assert_eq!(
                (cmd.app, cmd.more),
                (MacApp::Installed(name.into()), more),
                "{text}"
            );
        }
        assert_eq!(parse("打开默认浏览器").unwrap().app, MacApp::DefaultBrowser);
        assert_eq!(
            parse("打开图书馆网站，然后找开放时间").unwrap(),
            Command::new(MacApp::DefaultBrowser, true)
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
