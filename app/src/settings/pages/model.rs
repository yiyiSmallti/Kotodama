use kotodama_app_core::{local_models, settings::direct_defaults};

use super::*;

fn step(number: &'static str, title: &'static str) -> View {
    row()
        .child(
            label(number)
                .text_center()
                .font_weight(FontWeight::SEMIBOLD)
                .line_height(px(22.))
                .w(px(22.))
                .rounded_full()
                .bg(FILL),
        )
        .child(heading(title))
}

#[derive(PartialEq)]
pub(super) enum Discovery {
    Idle,
    Loading,
    Finished(Result<Vec<String>, String>),
}

fn local_http(s: &Draft) -> Option<String> {
    (s.connection == Connection::Direct
        && s.api_base.starts_with("http://")
        && matches!(s.remote(), Ok(false)))
    .then(|| s.api_base.clone())
}

fn discovery(d: Signal<Draft>, base: String) -> View {
    let state = signal(Discovery::Idle);
    discovery_panel(d, state, move || {
        if state.with(|s| matches!(s, Discovery::Loading))
            || d.with(local_http).as_ref() != Some(&base)
        {
            return;
        }
        state.set(Discovery::Loading);
        let requested = base.clone();
        spawn(async move {
            let result = blocking(move || local_models::list(&requested))
                .await
                .unwrap_or_else(|_| Err("检测中断，请重试或手动填写模型名称。".into()));
            state.try_set(Discovery::Finished(result));
        });
    })
}

pub(super) fn discovery_panel(
    d: Signal<Draft>,
    state: Signal<Discovery>,
    check: impl Fn() + 'static,
) -> View {
    let loading = move || state.with(|s| matches!(s, Discovery::Loading));
    view()
        .gap_2()
        .child(
            row()
                .child(
                    control(
                        move || {
                            if loading() {
                                "正在检测…"
                            } else {
                                "检测本机模型"
                            }
                        },
                        check,
                    )
                    .accessibility_label("检测本机模型")
                    .busy(loading)
                    .disabled(loading),
                )
                .child(
                    hint("仅读取本机模型列表，不发送画面或密钥。")
                        .flex_1()
                        .min_w_0(),
                ),
        )
        .child(dynamic(move || {
            state.with(|status| match status {
                Discovery::Idle | Discovery::Loading => None,
                Discovery::Finished(Err(e)) => Some(view().child(hint(e.clone()).text_color(WARN))),
                Discovery::Finished(Ok(names)) => {
                    Some(choices(d, names, move || state.set(Discovery::Idle)))
                }
            })
        }))
}

fn choices(d: Signal<Draft>, names: &[String], close: impl Fn() + Copy + 'static) -> View {
    let mut list = view().gap_1().p_1();
    for name in names {
        let value = name.clone();
        list = list.child(
            press(move || {
                d.update(|s| s.api_model.clone_from(&value));
                close();
            })
            .accessibility_label(format!("选择模型 {name}"))
            .min_h(px(32.))
            .px_2()
            .gap_2()
            .rounded(px(8.))
            .bg(FILL)
            .hover(|s| s.bg(RULE))
            .child(label(name.clone()).flex_1().min_w_0().truncate())
            .child(hint("选用")),
        );
    }
    view()
        .gap_1()
        .child(
            row()
                .child(
                    hint(format!(
                        "找到 {} 个模型，请选择支持图片输入的模型。",
                        names.len()
                    ))
                    .flex_1(),
                )
                .child(control("收起", close).accessibility_label("收起本机模型列表")),
        )
        .child(scroll().max_h(px(154.)).focusable(true).child(list))
}

// Keep the opt-in editable even when another setting prevents a scroll.
// A change to the other setting must never silently turn it on.
fn early_limits(s: &Draft) -> Option<String> {
    if !s.early_scroll && !s.early_navigation {
        return None;
    }
    let mut reasons = Vec::new();
    if !s.barge_in {
        reasons.push("「说话打断模型」已关闭");
    }
    if s.teaching {
        reasons.push("处于教学模式");
    }
    if s.model_speed == ModelSpeed::Thorough {
        reasons.push("模型速度为「深入」");
    }
    let action = match (s.early_scroll, s.early_navigation) {
        (true, true) => "滚动或导航",
        (true, false) => "滚动",
        _ => "导航",
    };
    (!reasons.is_empty()).then(|| format!("{}，当前不会提前{action}。", reasons.join("、")))
}

fn limited_toggle(
    title: &'static str,
    help: &'static str,
    checked: impl Fn() -> bool + Copy + 'static,
    set: impl Fn(bool) + 'static,
    limited: impl Fn() -> bool + Copy + 'static,
) -> View {
    // A checked switch is the stored preference. Let the user revoke it
    // even while blocked, but never accept a late opt-in from the old UI.
    let preference = setting_switch(title, checked, move |yes| {
        if !yes || !limited() {
            set(yes);
        }
    })
    .disabled(move || limited() && !checked())
    .opacity(move || if limited() { 0.55_f32 } else { 1. })
    .accessibility_hint(move || {
        limited().then(|| SharedString::from("暂不可用，已选的偏好可取消"))
    });
    line(
        title,
        help,
        view()
            .gap_1()
            .items_center()
            .child(when(limited, || hint("暂不可用").text_color(WARN)))
            .child(preference),
    )
}

fn speech(f: Form) -> View {
    let d = f.draft;
    let limited = move || d.with(Draft::has_instructions);
    // The gateway requires strict frame checks for recall and early
    // manipulation. A speculative read-only request has separate gates.
    let unchecked = move || limited() || f.allow_all.get();
    let language = |title, code: &'static str| {
        choice(
            title,
            move || d.with(|s| s.speech_language == code),
            move || d.update(|s| s.speech_language = code.into()),
        )
        .accessibility_label(format!("直连听写 · {title}"))
        .min_h(px(30.))
        .flex_1()
    };
    group()
        .child(heading("直连听写"))
        .child(trough()
            .child(language("自动", "auto"))
            .child(language("简体中文", "zh-CN"))
            .child(language("繁体中文", "zh-TW"))
            .child(language("英语", "en-US"))
            .child(language("关闭", "off")))
        .child(hint(move || d.with(|s| match s.speech_language.as_str() {
            "off" => "直连会话只接受键入指令。",
            "auto" => "自动使用 Mac 系统语言。若已配置 KOTODAMA_TRANSCRIPTION_MODEL，将优先把音频发到直连接口。",
            _ => "指定语言后仅在 Mac 上听写。模型接收转写文字和画面，不接收原始音频。",
        })))
        .child(when(move || d.with(|s| s.speech_language != "off"), || {
            hint("本机听写需 macOS 26 或更高版本和已安装的语言资源。在「屏幕与声音」打开扬声器和「说话打断模型」，即可在回答中插话。")
        }))
        .child(when(move || limited() && d.with(Draft::offers_visual_recall), move || {
            row()
                .child(hint("已设置常驻指令，画面回顾、预取、提前滚动和提前导航暂不可用。已选偏好会保留。")
                    .flex_1().min_w_0().text_color(WARN)
                    .accessibility_live_region(|| nsh_core::LiveRegion::Polite))
                .child(control("修改常驻指令", move || f.page.set(Page::Collaboration))
                    .accessibility_label("修改常驻指令"))
        }))
        .child(when(move || f.allow_all.get() && d.with(Draft::offers_visual_recall), || {
            hint("当前配置放行所有操作，无法启用画面回顾、提前滚动和提前导航。请在配置文件中关闭 unsafe_allow_all 后重新加载。")
                .text_color(WARN)
        }))
        .child(when(move || d.with(Draft::offers_speech_prefetch), move || {
            limited_toggle(
                "说话时预取 · GLM-5.3-Flash",
                "为缩短等待，每段话最多向配置的 API 提前发送一次请求，包含一张屏幕画面和未检测到敏感信息的简短转写，不含音频。请求可能转发给上游并额外消耗 Token。仅开预取时，等你说完才执行操作。",
                move || d.with(|s| s.speech_prefetch),
                move |v| d.update(|s| s.speech_prefetch = v),
                limited,
            )
        }))
        .child(when(move || d.with(Draft::offers_early_scroll), move || {
            view().gap_1()
                .child(rule())
                .child(limited_toggle(
                    "提前滚动 · GLM-5.3-Flash",
                    "使用本机听写。真实操作仍需另行确认。",
                    move || d.with(|s| s.early_scroll),
                    move |v| d.update(|s| s.early_scroll = v),
                    unchecked,
                ))
                .child(hint(crate::session::EARLY_SCROLL_NOTICE)
                    .text_color(move || if d.with(|s| s.early_scroll) { WARN } else { MUTED }))
                .child(rule())
                .child(limited_toggle(
                    "提前导航 · GLM-5.3-Flash",
                    crate::session::EARLY_NAVIGATION_NOTICE,
                    move || d.with(|s| s.early_navigation),
                    move |v| d.update(|s| s.early_navigation = v),
                    unchecked,
                ))
                .child(dynamic(move || d.with(early_limits).map(|reason| {
                    hint(reason).accessibility_live_region(|| nsh_core::LiveRegion::Polite)
                })))
        }))
        .child(when(move || d.with(Draft::offers_visual_recall), move || {
            view().gap_1()
                .child(rule())
                .child(limited_toggle(
                    "画面回顾 · GLM-5.3-Flash",
                    crate::session::VISUAL_RECALL_NOTICE,
                    move || d.with(|s| s.visual_recall),
                    move |v| d.update(|s| s.visual_recall = v),
                    unchecked,
                ))
        }))
}

fn rehearsal(f: Form) -> View {
    let d = f.draft;
    let file = f.audio_file;
    let details = signal(false);
    let ready =
        computed(move || d.with(|s| (!file.get() && *s == s.with_preset(s.mic)).then_some(s.mic)));
    group()
        .px(px(12.)).py(px(8.)).gap_1()
        .child(row().element_ref(&f.preset_heading)
            .child(heading("快速演练 · Magpie").flex_1().min_w_0())
            .child(control("键盘演练", move || f.request_preset(false))
                .px_2()
                .accessibility_label("填入键盘演练设置")
                .selected(move || ready.get() == Some(false))
                .disabled(move || file.get() || ready.get() == Some(false) || f.busy.get()))
            .child(primary("语音演练", move || f.request_preset(true))
                .px_2()
                .accessibility_label("一键填入演练设置")
                .selected(move || ready.get() == Some(true))
                .disabled(move || file.get() || ready.get() == Some(true) || f.busy.get()))
            .child(press(move || details.update(|open| *open = !*open))
                .accessibility_label("演练详情")
                .expanded(move || Some(details.get()))
                .min_h(px(30.)).px_1().rounded(px(7.)).hover(|s| s.bg(FILL))
                .child(label(move || if details.get() { "收起 ▴" } else { "详情 ▾" }))))
        .child(hint(move || {
            let devices = match ready.get() {
                Some(true) if f.dirty() => "核对显示器并保存。将录屏开麦。",
                Some(false) if f.dirty() => "核对显示器并保存。会话只录屏。",
                Some(true) => "语音演练会录屏并开启麦克风。",
                Some(false) => "键盘演练会录屏，不开麦。",
                None => "仅填草稿，开始后才录屏或开麦。",
            };
            format!("{devices}画面和文字可能经 Magpie 转发至云端。")
        }))
        .child(when(move || details.get(), move || {
            view().gap_2()
                .child(rule())
                .child(hint("两种演练都使用本机 Magpie 5.3 Flash、真实屏幕、自动灵动岛和说话打断，关闭真实操作、预取、提前滚动、提前导航和画面回顾。"))
                .child(hint("键盘演练关闭麦克风、扬声器和听写。语音演练开启三者，音频留在 Mac，需 macOS 26 或以上和中文听写资源。"))
                .child(hint("仅填入设置，保存前可还原。不会自动授权、开麦或录屏。开始时可按提示授权一次或开启一键待命。"))
                .child(when(move || ready.get() == Some(true), move || {
                    view().gap_1()
                        .child(hint(move || d.with(|s| if s.voice_hotkey.is_empty() {
                            "全局语音键可选，留空即关闭。".to_owned()
                        } else {
                            format!("全局语音键 · {}", s.voice_hotkey)
                        })))
                        .child(voice_choices(f))
                        .child(dynamic(move || f.voice_error.get().map(|reason| hint(reason).text_color(WARN))))
                }))
        }))
}

fn direct(f: Form) -> View {
    let d = f.draft;
    let (local_base, local_model) = direct_defaults();
    // Each address owns its request and results. Editing it or leaving direct
    // mode disposes this region, so a late reply cannot fill a different form.
    let local = computed(move || d.with(local_http));
    let entry = |title, input: View| {
        row()
            .items_start()
            .child(label(title).w(px(66.)).line_height(px(34.)))
            .child(input.flex_1().min_w_0())
    };
    group()
        .py(px(8.))
        .gap_2()
        .child(
            row()
                .flex_wrap()
                .child(step("2", "填写直连信息"))
                .child(view().flex_1())
                .child(control("使用本机默认值", move || {
                    d.update(|s| {
                        s.api_base = local_base.into();
                        s.api_model = local_model.into();
                    });
                })),
        )
        .child(entry(
            "模型名称",
            checked_field(
                f.model_name,
                field(
                    "模型名称",
                    move || d.with(|s| s.api_model.clone()),
                    move |v| d.update(|s| s.api_model = v),
                )
                .placeholder(local_model),
                move || d.with(|s| !valid_api_model(&s.api_model)),
                "请填写模型名称，去掉首尾空格和换行，最多 512 字节。",
            ),
        ))
        .child(entry(
            "API 基址",
            checked_field(
                f.model_address,
                field(
                    "API 基址",
                    move || d.with(|s| s.api_base.clone()),
                    move |v| d.update(|s| s.api_base = v),
                )
                .keyboard_type(KeyboardType::Url)
                .placeholder(local_base),
                move || d.with(|s| s.remote().is_err()),
                "远程请用 HTTPS，仅本机可用 HTTP。地址中不能有凭据、查询参数或片段。",
            ),
        ))
        .child(dynamic(move || {
            d.with(|s| {
                matches!(s.remote(), Ok(true)).then(|| {
                    hint(format!("画面和消息将发往 {}", destination(&s.api_base))).text_color(WARN)
                })
            })
        }))
        .child(dynamic(move || local.get().map(|base| discovery(d, base))))
        .child(
            row()
                .flex_wrap()
                .child(
                    control("Magpie · GLM-5.3-Flash", move || {
                        d.update(Draft::magpie_model);
                    })
                    .accessibility_label("使用 Magpie 的 GLM-5.3-Flash"),
                )
                .child(
                    hint("使用本机 Magpie 服务，可能转发到云端。")
                        .flex_1()
                        .min_w_0(),
                ),
        )
        .child(hint("需要支持图片输入的视觉模型和兼容 OpenAI 的接口。"))
}

fn websocket(f: Form) -> View {
    let d = f.draft;
    group()
        .child(step("2", "填写实时模型地址"))
        .child(checked_field(
            f.model_address,
            field(
                "模型地址",
                move || d.with(|s| s.websocket.clone()),
                move |v| d.update(|s| s.websocket = v),
            )
            .keyboard_type(KeyboardType::Url)
            .placeholder("ws://localhost:9000"),
            move || d.with(|s| s.remote().is_err()),
            "请填写完整的 ws:// 或 wss:// 模型地址。",
        ))
        .child(hint(
            "连接 Kotodama 实时模型服务。地址会按原文保存，远程建议使用 wss://。",
        ))
}

fn local(d: Signal<Draft>) -> View {
    group()
        .child(step("2", "在会话中输入文字指令"))
        .child(
            view()
                .rounded(px(9.))
                .bg(BACK)
                .p_3()
                .gap_2()
                .child(label("圈出保存按钮").selectable(true))
                .child(label("点击“发送”").selectable(true)),
        )
        .child(hint(
            "遇到同名按钮，先按提示选择目标。例如，回复「第二个」。",
        ))
        .child(
            label(move || {
                d.with(|s| {
                    if s.teaching {
                        "教学模式只标注目标。关闭教学模式后，每次点击前仍需你批准。"
                    } else if !s.live {
                        "演练模式只记录动作。真实点击前需要你逐次批准。"
                    } else {
                        "每次点击前都需要你批准。"
                    }
                })
            })
            .text_color(WARN),
        )
        .child(when(
            move || d.with(|s| s.screen == Screen::Synthetic),
            || hint("要识别桌面文字，请在「屏幕与声音」中选择「真实屏幕」。"),
        ))
}

fn disclosure(s: &Draft) -> Text {
    match s.remote() {
        Err(_) => hint("填写有效地址后，这里会显示模型服务的位置。"),
        Ok(false) if s.connection == Connection::Mock => hint(
            "mock 支持离线演示，无需模型服务。试试「帮我圈出屏幕右上角」或「用箭头指向屏幕中间」。这些短句只按方位标注，查找按钮文字可选「本机识字」。",
        ),
        Ok(false) if s.connection == Connection::Local => hint(
            "只在你请求定位文字时运行本机文字识别（OCR），画面不会发往远程模型。无需 API 密钥，不支持语音输入。",
        ),
        Ok(false) => {
            hint("连接到本机服务。它可能将画面、消息和常驻指令转发给上游模型。保存后下次会话生效。")
        }
        Ok(true) => {
            let (endpoint, data) = if s.connection == Connection::Direct {
                (&s.api_base, "画面、消息和常驻指令")
            } else {
                (&s.websocket, "画面、消息、常驻指令和已启用的音频")
            };
            label(format!(
                "{data}可能发送到 {}。请确认你信任此服务。",
                destination(endpoint)
            ))
            .text_color(WARN)
        }
    }
}

fn screen_summary(f: Form) -> View {
    row()
        .child(glyph(icon::SCREEN, MUTED))
        .child(
            hint(move || {
                f.draft.with(|s| match (s.screen, s.monitor) {
                    (Screen::Synthetic, _) => "测试画面 · 看不到桌面".to_owned(),
                    (Screen::Native, Some(i)) => {
                        format!("真实屏幕 · 显示器 {}", i.saturating_add(1))
                    }
                    (Screen::Native, None) => "真实屏幕 · 跟随主屏幕".to_owned(),
                })
            })
            .flex_1()
            .min_w_0(),
        )
        .child(
            control("核对显示器", move || f.page.set(Page::Devices))
                .accessibility_label("核对显示器"),
        )
        .child(cfg!(target_os = "macos").then(|| {
            control("查看权限", move || f.page.set(Page::Permissions))
                .accessibility_label("查看权限")
        }))
}

pub(super) fn page(f: Form) -> View {
    let d = f.draft;
    let mode = computed(move || d.with(|s| s.connection));
    // Keep the preset where the user clicked it. In particular don't move an
    // existing direct model's API fields out of view while they're edited.
    let first = d.with_untracked(|s| {
        s.connection == Connection::Mock
            || s.connection == Connection::Direct
                && s.api_base == MAGPIE_BASE
                && s.api_model == MAGPIE_MODEL
    });
    let presets = move || {
        when(
            move || {
                cfg!(target_os = "macos")
                    && matches!(mode.get(), Connection::Mock | Connection::Direct)
            },
            move || rehearsal(f),
        )
    };
    let option = |title, connection| {
        choice(
            title,
            move || mode.get() == connection,
            move || d.update(|s| s.connection = connection),
        )
        .accessibility_label(title)
        .min_h(px(30.))
        .px_1()
        .flex_1()
    };
    view()
        .gap_2()
        .child(screen_summary(f))
        .child(when(move || cfg!(target_os = "macos") && f.audio_file.get(), || {
            hint("已指定音频文件，无法填入演练预设。请先移除配置中的 client.audio_file，再重新加载。").text_color(WARN)
        }))
        .child(first.then(presets))
        .child(
            group().py(px(7.)).gap_1().child(step("1", "选择模型来源")).child(
                trough()
                    .child(option("直连 API", Connection::Direct))
                    .child(option("WebSocket", Connection::WebSocket))
                    .child(option("模拟 mock", Connection::Mock))
                    .child(option("本机识字", Connection::Local)),
            ),
        )
        .child(when(
            move || mode.get() == Connection::Direct,
            move || direct(f),
        ))
        .child((!first).then(presets))
        .child(when(
            move || cfg!(target_os = "macos") && mode.get() == Connection::Direct,
            move || speech(f),
        ))
        .child(when(
            move || mode.get() == Connection::WebSocket,
            move || websocket(f),
        ))
        .child(when(
            move || mode.get() == Connection::Local,
            move || local(d),
        ))
        .child(
            group()
                .child(dynamic(move || {
                    let number = if mode.get() == Connection::Mock {
                        "2"
                    } else {
                        "3"
                    };
                    step(number, "确认数据去向")
                }))
                .child(dynamic(move || d.with(disclosure)))
                .child(when(move || mode.get() == Connection::Local, || {
                    hint("macOS 和 Windows 使用系统自带的文字识别。Linux 需在系统中安装 Tesseract。")
                }))
                .child(when(move || mode.get() == Connection::Direct, move || {
                    view().gap_2()
                        .child(hint("可选密钥仅从环境变量 KOTODAMA_API_KEY 读取，只通过 HTTPS 发送。请勿把密钥填入地址。"))
                        .child(when(move || d.with(|s| s.speech_language == "auto"), || hint("设置环境变量 KOTODAMA_TRANSCRIPTION_MODEL 后，自动模式会把启用的音频发到同一接口转写。")))
                })),
        )
}
