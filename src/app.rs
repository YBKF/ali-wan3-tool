//! 主界面：参考图 + 提示词 + 参数 → 创建任务 → 轮询 → 自动下载。
//!
//! 持久化约定：
//! - 连接设置（API Key / 业务空间 ID / 地域 / 输出目录）在弹窗里编辑，点「保存」写入 config.json
//! - 每个模型自己的参数页把生成参数写入 `config.<model>.json`
//! - 提示词单独存到 prompt.txt，所有模型共用，停止输入 3 秒后自动保存

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::base::{Link, StyledExt};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{
    ActiveTheme, IndexPath, Sizable, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    input::{InputEvent, InputState, Textarea, TextareaState},
    notification::Notification,
    progress::Progress,
    select::{SearchableVec, Select, SelectEvent, SelectState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, Render, SharedString, Subscription, Window, div, px,
};
use semver::Version;

use crate::api::{self, CreateRequest, MediaItem, Parameters, RequestInput, Usage};
use crate::config::{self, Config, MODELS, ModelConfig, ModelSpec, REGIONS, model_spec};
use crate::constants::VERSION;
use crate::media;
use crate::params_panel::ParamsPanel;
use crate::settings::SettingsForm;
use crate::task::{
    self, Debouncer, Phase, PhaseKind, PollOutcome, ResultInfo, download_with_progress, offload,
    poll_until_done, update_view, write_after_debounce,
};
use crate::templates_ui::PromptTemplatesDialog;
use crate::types::update::RepoVersion;
use crate::ui::{self, Palette};

/// 提示词停止输入后多久落盘
const PROMPT_SAVE_DELAY: Duration = Duration::from_secs(3);
/// 连接设置修改后多久落盘（防抖，连续点击只写一次）
const CONFIG_SAVE_DELAY: Duration = Duration::from_millis(400);
/// 轮询期间每几次查询记一条通知，避免刷屏
const POLL_LOG_EVERY: u32 = 4;

/// 输出文件名带时间戳，避免同一秒内多次生成互相覆盖。
fn output_path(output_dir: &str, spec: &ModelSpec) -> PathBuf {
    PathBuf::from(output_dir).join(format!(
        "{}-{}.mp4",
        spec.file_prefix,
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ))
}

// ------------------------------------------------------------------ 主视图

pub struct WanApp {
    config: Config,

    api_key: Entity<InputState>,
    workspace_id: Entity<InputState>,
    output_dir: Entity<InputState>,
    region_index: usize,
    settings_auto_opened: bool,
    update_available_dialog_opened: bool,

    prompt: Entity<TextareaState>,

    /// 当前模型家族（`ModelSpec::id`）
    current_model: &'static str,
    /// header 里的模型选择器
    model_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// 每个模型自己的参数页：启动时全部建好，切换只是换渲染对象
    panels: HashMap<&'static str, Entity<ParamsPanel>>,

    /// 单实例模式：只在启动时读取，运行中改动下次启动才生效
    single_instance: bool,

    phase: Phase,
    /// 待推送的通知，在下一帧统一交给窗口右上角的 Notification 组件
    notifications: Vec<Notification>,
    message: Option<SharedString>,
    result: Option<ResultInfo>,

    /// 落盘防抖：连接设置与提示词各一份，互不干扰
    config_saver: Debouncer,
    prompt_saver: Debouncer,
    prompt_dirty: bool,
    prompt_status: Option<SharedString>,

    _prompt_subscription: Subscription,
    _model_select_subscription: Subscription,
}

impl WanApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut config = Config::load();
        let current_model = model_spec(&config.model).id;
        config.model = current_model.to_string();
        let current_index = MODELS
            .iter()
            .position(|spec| spec.id == current_model)
            .unwrap_or(0);

        let api_key = ui::text_input(window, cx, "sk-…", config.api_key.clone());
        let workspace_id = ui::text_input(
            window,
            cx,
            "业务空间 ID，例如 ws-xxxxxxxx",
            config.workspace_id.clone(),
        );
        let output_dir = ui::text_input(window, cx, "视频保存目录", config.output_dir.clone());
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(5)
                .placeholder("描述视频；可用「图1」「图2」指代上方的参考图")
                .default_value(Config::load_prompt())
        });

        let owner = cx.weak_entity();

        let model_items: Vec<SharedString> = MODELS
            .iter()
            .map(|spec| SharedString::from(spec.label))
            .collect();
        let model_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(model_items),
                Some(IndexPath::new(current_index)),
                window,
                cx,
            )
        });

        let model_select_subscription = cx.subscribe(
            &model_select,
            |this, _state, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(value)) = event else {
                    return;
                };
                if let Some(spec) = MODELS.iter().find(|spec| spec.label == value.as_ref()) {
                    this.switch_model(spec, cx);
                }
            },
        );

        // 两个模型的参数页都先建好：切换时不需要再从事件回调里拿 `Window`
        let panels = MODELS
            .iter()
            .map(|spec| {
                let panel_config = ModelConfig::load_for(spec);
                let panel =
                    cx.new(|cx| ParamsPanel::new(spec, panel_config, owner.clone(), window, cx));
                (spec.id, panel)
            })
            .collect::<HashMap<_, _>>();

        let prompt_subscription = cx.subscribe(&prompt, |this, _state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.mark_prompt_dirty(cx);
            }
        });

        Self {
            region_index: REGIONS
                .iter()
                .position(|(_, value)| *value == config.region)
                .unwrap_or(0),
            single_instance: config.single_instance,
            settings_auto_opened: false,
            update_available_dialog_opened: false,
            config,
            api_key,
            workspace_id,
            output_dir,
            prompt,
            current_model,
            model_select,
            panels,
            phase: Phase::Idle,
            notifications: Vec::new(),
            message: None,
            result: None,
            config_saver: Debouncer::default(),
            prompt_saver: Debouncer::default(),
            prompt_dirty: false,
            prompt_status: None,
            _prompt_subscription: prompt_subscription,
            _model_select_subscription: model_select_subscription,
        }
    }

    // ---------------------------------------------------------------- 模型切换

    fn current_spec(&self) -> &'static ModelSpec {
        model_spec(self.current_model)
    }

    fn current_panel(&self) -> Option<Entity<ParamsPanel>> {
        self.panels.get(self.current_model).cloned()
    }

    /// 切换模型家族：立即加载该模型自己的参数页与配置。
    fn switch_model(&mut self, spec: &'static ModelSpec, cx: &mut Context<Self>) {
        if self.current_model == spec.id {
            return;
        }
        self.current_model = spec.id;
        self.config.model = spec.id.to_string();
        if let Err(error) = self.config.save() {
            self.log(format!("配置保存失败：{error}"), cx);
        }
        self.log(format!("已切换到 {} 模型", spec.label), cx);
        cx.notify();
    }

    // ---------------------------------------------------------------- 配置快照

    fn snapshot_config(&self, cx: &Context<Self>) -> Config {
        let mut config = self.config.clone();
        config.api_key = self.api_key.read(cx).value().trim().to_string();
        config.workspace_id = self.workspace_id.read(cx).value().trim().to_string();
        config.output_dir = self.output_dir.read(cx).value().trim().to_string();
        config.region = REGIONS[self.region_index].1.to_string();
        config.model = self.current_model.to_string();
        config.single_instance = self.single_instance;
        config
    }

    // ---------------------------------------------------------------- 提示出口

    /// 排队一条通知，下一帧由 `Render for WanApp` 推送到窗口右上角。
    fn push_note(&mut self, cx: &mut Context<Self>, note: Notification) {
        self.notifications.push(note);
        cx.notify();
    }

    /// 过程信息，以 info 通知呈现。
    pub(crate) fn log(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.push_note(cx, Notification::info(message.into()));
    }

    /// 需要用户注意但不致命的问题，以 warning 通知呈现。
    pub(crate) fn warn(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.message = Some(SharedString::from(message.clone()));
        self.push_note(cx, Notification::warning(message));
    }

    /// 失败，以常驻的 error 通知呈现（需手动关闭）。
    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.phase = Phase::Failed(SharedString::from(message.clone()));
        self.message = Some(SharedString::from(message.clone()));
        self.push_note(cx, Notification::error(message).autohide(false));
    }

    // ---------------------------------------------------------------- 持久化

    /// 生成参数一改就落盘；连续点击只写最后一次。
    fn mark_config_dirty(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let revision = self.config_saver.bump();
        let config = self.snapshot_config(cx);
        self.config = config.clone();

        cx.spawn(async move |this, cx| {
            let outcome = write_after_debounce(
                &this,
                cx,
                delay,
                |app| app.config_saver.is_current(revision),
                move || config.save(),
            )
            .await;

            if let Some(Err(error)) = outcome {
                update_view(&this, cx, |app, cx| {
                    app.log(format!("参数保存失败：{error:#}"), cx)
                });
            }
        })
        .detach();
    }

    /// 提示词停止输入 3 秒后写入 prompt.txt。
    fn mark_prompt_dirty(&mut self, cx: &mut Context<Self>) {
        let revision = self.prompt_saver.bump();
        let text = self.prompt.read(cx).value().to_string();
        self.prompt_dirty = true;
        self.prompt_status = Some(SharedString::from("待保存…"));
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = write_after_debounce(
                &this,
                cx,
                PROMPT_SAVE_DELAY,
                |app| app.prompt_saver.is_current(revision),
                move || Config::save_prompt(&text),
            )
            .await;

            let Some(outcome) = outcome else {
                return;
            };
            update_view(&this, cx, |app, cx| {
                app.prompt_dirty = false;
                app.prompt_status = Some(match &outcome {
                    Ok(()) => SharedString::from("已保存"),
                    Err(error) => {
                        app.log(format!("提示词保存失败：{error:#}"), cx);
                        SharedString::from(format!("保存失败：{error}"))
                    }
                });
            });
        })
        .detach();
    }

    /// 把 `text` 替换到提示词输入框。
    pub(crate) fn replace_prompt(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt.update(cx, |state, cx| {
            state.set_value(SharedString::new(text), window, cx);
        });
        self.mark_prompt_dirty(cx);
        cx.notify();
    }

    // ---------------------------------------------------------------- 提示词模版弹窗

    fn open_prompt_templates_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        let panel = cx.new(|_| PromptTemplatesDialog::new(owner));

        window.open_dialog(cx, move |dialog, _window, _cx| {
            let panel = panel.clone();
            dialog
                .title("提示词模版管理")
                .w(px(640.))
                .child(panel)
                .footer(
                    DialogFooter::new().child(
                        Button::new("prompt-templates-close")
                            .label("关闭")
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    // ---------------------------------------------------------------- 连接设置弹窗

    fn open_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        let api_key = self.api_key.clone();
        let workspace_id = self.workspace_id.clone();
        let output_dir = self.output_dir.clone();
        let region_index = self.region_index;
        let form = cx.new(move |_| {
            SettingsForm::new(owner, api_key, workspace_id, output_dir, region_index)
        });

        let footer_form = form.clone();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let form = form.clone();
            let footer_form = footer_form.clone();
            dialog.title("连接设置").w(px(580.)).child(form).footer(
                DialogFooter::new()
                    .child(
                        Button::new("settings-close")
                            .label("关闭")
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("settings-save")
                            .label("保存")
                            .primary()
                            .on_click(move |_, window, cx| {
                                // 业务空间 ID 为空等情况保存会失败：保留弹窗让用户改
                                let saved = footer_form.update(cx, |form, cx| form.save(cx));
                                if saved {
                                    window.close_dialog(cx);
                                }
                            }),
                    ),
            )
        });
    }

    // ---------------------------------------------------------------- 更新检查弹窗
    fn open_update_available_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, move |dialog, _window, cx| {
            let theme = cx.theme();

            dialog
                .title("有新版本可用")
                .child(
                    v_flex().child(
                        Link::new("update-release-addr")
                            .href("https://gitee.com/YBKF/ali-wan3-tool/releases/latest")
                            .open_with(|href, _, _, cx| cx.open_url(href))
                            .cursor_pointer()
                            .h_7()
                            .px_3()
                            .py_0()
                            .flex()
                            .items_center()
                            .border_1()
                            .border_color(theme.border)
                            .text_color(theme.link)
                            .font_light()
                            .child("打开最新发布版页面 →"),
                    ),
                )
                .footer(
                    DialogFooter::new().child(
                        Button::new("update-close")
                            .label("关闭")
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    /// 连接设置弹窗的落盘入口：写回地域并整体保存一次。
    ///
    /// 业务空间 ID 是必填项（接口只支持业务空间专属域名），为空时直接拒绝保存。
    pub(crate) fn apply_connection_settings(
        &mut self,
        region_index: usize,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if self.workspace_id.read(cx).value().trim().is_empty() {
            anyhow::bail!("业务空间 ID 不能为空：接口仅支持业务空间专属域名");
        }

        self.region_index = region_index;
        let config = self.snapshot_config(cx);
        config.save()?;
        self.config = config;
        cx.notify();
        Ok(())
    }

    // ---------------------------------------------------------------- 生成流程

    /// 生成完成，切入下载阶段。
    fn begin_download(&mut self, elapsed: Duration, usage: Option<&Usage>, cx: &mut Context<Self>) {
        self.phase = Phase::Downloading {
            received: 0,
            total: 0,
        };
        self.log(
            format!(
                "生成完成（耗时 {}），开始下载…",
                task::format_elapsed(elapsed)
            ),
            cx,
        );
        if let Some(usage) = usage {
            self.log(format!("用量：{}", usage.describe()), cx);
        }
    }

    /// 下载结束。
    ///
    /// 下载失败不算流程失败：视频已经生成，链接 24 小时内还能救回来。
    fn finish_download(
        &mut self,
        video_url: String,
        destination: PathBuf,
        usage: Option<Usage>,
        downloaded: Result<u64, String>,
        elapsed: Duration,
        cx: &mut Context<Self>,
    ) {
        let saved = match downloaded {
            Ok(bytes) => {
                self.log(
                    format!(
                        "已保存 {}（{}）",
                        destination.display(),
                        media::human_size(bytes)
                    ),
                    cx,
                );
                self.message = Some(SharedString::from(format!(
                    "已保存到 {}",
                    destination.display()
                )));
                Some(destination)
            }
            Err(error) => {
                self.warn(
                    format!("视频已生成但下载失败：{error}。链接 24 小时内有效，请尽快手动下载"),
                    cx,
                );
                None
            }
        };

        self.phase = Phase::Done;
        self.result = Some(ResultInfo {
            video_url,
            saved,
            usage,
            elapsed,
        });
    }

    fn start_generation(&mut self, cx: &mut Context<Self>) {
        if self.phase.is_busy() {
            return;
        }

        let spec = self.current_spec();
        let config = self.snapshot_config(cx);
        let Some(panel) = self.current_panel() else {
            self.warn("当前模型的参数页尚未初始化", cx);
            return;
        };
        let model_config = panel.read(cx).snapshot(cx);
        let images = panel.read(cx).images().to_vec();

        self.config = config.clone();

        let prompt = self.prompt.read(cx).value().trim().to_string();
        let prompt_chars = prompt.chars().count();

        if config.api_key.is_empty() {
            self.warn("请先在「连接设置」里填写 API Key", cx);
            return;
        }
        if config.workspace_id.is_empty() {
            self.warn(
                "请先在「连接设置」里填写业务空间 ID：接口仅支持业务空间专属域名",
                cx,
            );
            return;
        }
        if config.output_dir.is_empty() {
            self.warn("请填写输出目录", cx);
            return;
        }
        if prompt.is_empty() && images.is_empty() {
            self.warn("提示词与参考图至少填入其一", cx);
            return;
        }
        if images.len() > spec.max_images {
            self.warn(format!("参考图最多 {} 张", spec.max_images), cx);
            return;
        }
        if prompt_chars > spec.prompt_max_chars {
            self.warn(
                format!(
                    "提示词最多 {} 字符（当前 {} 字符，中文按字符计），请精简后再提交",
                    spec.prompt_max_chars, prompt_chars
                ),
                cx,
            );
            return;
        }

        if let Err(error) = config.save() {
            self.log(format!("配置保存失败：{error}"), cx);
        }
        if let Err(error) = model_config.save_for(spec) {
            self.log(format!("模型参数保存失败：{error}"), cx);
        }

        let request = CreateRequest {
            model: model_config.api_model(spec),
            input: RequestInput {
                prompt: (!prompt.is_empty()).then(|| prompt.clone()),
                media: images
                    .iter()
                    .map(|image| MediaItem {
                        kind: "reference_image".to_string(),
                        url: image.media_url.clone(),
                    })
                    .collect(),
            },
            parameters: Parameters {
                resolution: model_config.resolution.clone(),
                ratio: model_config.ratio.clone(),
                duration: model_config.duration,
                audio: model_config.audio,
            },
        };

        self.result = None;
        self.message = None;
        self.phase = Phase::Submitting;
        self.log(
            format!(
                "提交任务 {}（{}） model={} resolution={} ratio={} duration={} audio={} 参考图={}张",
                spec.label,
                if model_config.version == config::VERSION_PRIME {
                    "优速版"
                } else {
                    "标准版"
                },
                request.model,
                model_config.resolution,
                model_config.ratio,
                if model_config.duration < 0 {
                    "智能".to_string()
                } else {
                    format!("{}s", model_config.duration)
                },
                model_config.audio,
                images.len()
            ),
            cx,
        );

        let started = Instant::now();
        let create_config = config.clone();

        cx.spawn(async move |this, cx| {
            let request_config = create_config.clone();
            let created = offload(cx, move || api::create_task(&request_config, &request)).await;

            let task_id = match created {
                Ok(task_id) => task_id,
                Err(error) => {
                    update_view(&this, cx, |app, cx| app.fail(format!("{error:#}"), cx));
                    return;
                }
            };

            update_view(&this, cx, |app, cx| {
                app.phase = Phase::Polling {
                    status: SharedString::from("PENDING"),
                    polls: 0,
                };
                app.log(format!("任务已创建：{task_id}"), cx);
            });

            let outcome = poll_until_done(cx, &create_config, &task_id, |cx, status, poll| {
                update_view(&this, cx, |app, cx| {
                    app.phase = Phase::Polling {
                        status: SharedString::from(status),
                        polls: poll,
                    };
                    // 每 4 次（约 1 分钟）报一次心跳，避免刷屏
                    if poll % POLL_LOG_EVERY == 0 {
                        app.log(
                            format!(
                                "{status} · 已等待 {}",
                                task::format_elapsed(started.elapsed())
                            ),
                            cx,
                        );
                    }
                });
            })
            .await;

            match outcome {
                Ok(PollOutcome::Succeeded { video_url, usage }) => {
                    let elapsed = started.elapsed();
                    let destination = output_path(&create_config.output_dir, spec);
                    update_view(&this, cx, |app, cx| {
                        app.begin_download(elapsed, usage.as_ref(), cx)
                    });

                    let downloaded = download_with_progress(
                        cx,
                        &video_url,
                        &destination,
                        |cx, received, total| {
                            update_view(&this, cx, |app, _| {
                                app.phase = Phase::Downloading { received, total };
                            });
                        },
                    )
                    .await;

                    update_view(&this, cx, |app, cx| {
                        app.finish_download(video_url, destination, usage, downloaded, elapsed, cx)
                    });
                }
                Ok(PollOutcome::Failed { code, message }) => {
                    update_view(&this, cx, |app, cx| {
                        app.fail(format!("任务失败：{code} {message}"), cx)
                    });
                }
                Err(error) => update_view(&this, cx, |app, cx| app.fail(error, cx)),
            }
        })
        .detach();
    }

    // ---------------------------------------------------------------- 渲染

    fn endpoint_summary(&self, cx: &Context<Self>) -> SharedString {
        let workspace = self.workspace_id.read(cx).value().trim().to_string();
        let (region_name, region) = REGIONS[self.region_index];
        if workspace.is_empty() {
            SharedString::from(format!("未配置业务空间 ID · {region_name} 地域"))
        } else {
            SharedString::from(format!("端点 {workspace}.{region}.maas.aliyuncs.com"))
        }
    }

    fn render_header(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let spec = self.current_spec();
        let busy = self.phase.is_busy();

        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_4()
            .px_5()
            .py_3()
            .border_b_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(div().text_lg().child(spec.title))
                            .child(Select::new(&self.model_select).w(px(190.)).disabled(busy)),
                    )
                    .child(ui::hint(p, spec.hint)),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(ui::hint(p, self.endpoint_summary(cx)))
                    .child(
                        Switch::new("single-instance-switch")
                            .label("单实例模式 · 重启生效")
                            .checked(self.single_instance)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.single_instance = *checked;
                                this.mark_config_dirty(CONFIG_SAVE_DELAY, cx);
                            })),
                    )
                    .child(
                        Button::new("open-settings")
                            .label("连接设置")
                            .outline()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_settings_dialog(window, cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_prompt(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let spec = self.current_spec();
        let status = self
            .prompt_status
            .clone()
            .unwrap_or_else(|| SharedString::from("已保存"));
        let chars = self.prompt.read(cx).value().to_string().chars().count();

        let body = v_flex()
            .gap_2()
            .w_full()
            .child(
                h_flex().w_full().items_center().gap_3().child(
                    Button::new("manage-prompt-templates")
                        .label("管理提示词模版")
                        .primary()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_prompt_templates_dialog(window, cx)
                        })),
                ),
            )
            .child(ui::scroll_contained(Textarea::new(&self.prompt).w_full()))
            .child(ui::hint(
                p,
                format!(
                    "最多 {} 字符（当前 {chars} 字符）；用「图1」「图2」指代参考图的排列顺序。",
                    spec.prompt_max_chars
                ),
            ))
            .child(ui::hint(
                p,
                format!(
                    "提示词修改后 3 秒自动保存到 {} · {status}",
                    Config::prompt_file_path().display()
                ),
            ))
            .into_any_element();

        ui::section(p, Some("提示词 prompt"), None, body)
    }

    fn render_result(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(result) = self.result.as_ref() else {
            return div().into_any_element();
        };

        let video_url = result.video_url.clone();
        let saved = result.saved.clone();
        let elapsed = task::format_elapsed(result.elapsed);
        let usage_text = result.usage.as_ref().map(|usage| usage.describe());

        let saved_text = match saved.as_ref() {
            Some(path) => format!("已保存：{}", path.display()),
            None => "未保存到本地（链接 24 小时内有效）".to_string(),
        };

        let mut body = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child(SharedString::from(saved_text)))
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted_fg)
                    .child(SharedString::from(format!("生成耗时 {elapsed}"))),
            );

        if let Some(usage_text) = usage_text {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(p.muted_fg)
                    .child(SharedString::from(usage_text)),
            );
        }

        body = body.child(
            div()
                .text_sm()
                .text_color(p.muted_fg)
                .child(SharedString::from(video_url.clone())),
        );

        let mut actions = h_flex().gap_2();

        if let Some(path) = saved.clone() {
            let play_path = path.clone();
            actions = actions.child(
                Button::new("open-video")
                    .label("播放视频")
                    .primary()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.open_with_system(&play_path);
                    })),
            );
            let folder = path.clone();
            actions = actions.child(
                Button::new("reveal-video")
                    .label("打开所在文件夹")
                    .outline()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.reveal_path(&folder);
                    })),
            );
        }

        let link = video_url.clone();
        actions = actions.child(
            Button::new("open-link")
                .label("打开视频链接")
                .outline()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.open_url(&link);
                })),
        );

        body = body.child(actions);

        ui::section(p, Some("生成结果"), None, body.into_any_element())
    }

    fn render_footer(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.phase.is_busy();
        let color = match self.phase.kind() {
            PhaseKind::Idle => p.muted_fg,
            PhaseKind::Busy | PhaseKind::Done => p.primary,
            PhaseKind::Failed => p.danger,
        };
        // 阶段自己说不清的时候，回落到最近一条提示
        let detail = self
            .phase
            .detail()
            .or_else(|| self.message.as_ref().map(|message| message.to_string()))
            .unwrap_or_default();
        let progress = self.phase.progress();

        v_flex()
            .w_full()
            .child(
                v_flex()
                    .gap_2()
                    .w_full()
                    .px_5()
                    .py_3()
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        h_flex().gap_3().items_center().justify_between().child(
                            Button::new("generate")
                                .label(if busy { "生成中…" } else { "开始生成" })
                                .primary()
                                .loading(busy)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.start_generation(cx)
                                })),
                        ),
                    ),
            )
            .when(busy, |this| {
                this.child(
                    Progress::new("run-progress")
                        .xsmall()
                        .rounded(px(0.))
                        .value(progress.unwrap_or(0.))
                        .loading(progress.is_none()),
                )
            })
            .child(
                StatusBar::new().left(
                    h_flex()
                        .gap_3()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .text_sm()
                                .font_bold()
                                .text_color(color)
                                .child(self.phase.label()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(p.muted_fg)
                                .overflow_hidden()
                                .text_ellipsis()
                                .flex_1()
                                .child(SharedString::from(detail)),
                        ),
                ),
            )
            .into_any_element()
    }
}

impl Render for WanApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 把排队的过程信息/错误推到窗口右上角的 Notification 层
        if !self.notifications.is_empty() {
            let notes = std::mem::take(&mut self.notifications);
            window.defer(cx, move |window, cx| {
                for note in notes {
                    window.push_notification(note, cx);
                }
            });
        }

        // 未配置 API Key 或业务空间 ID 时自动弹出连接设置（两者都缺一不可）
        if !self.settings_auto_opened {
            self.settings_auto_opened = true;
            if self.api_key.read(cx).value().trim().is_empty()
                || self.workspace_id.read(cx).value().trim().is_empty()
            {
                let entity = cx.entity();
                window.defer(cx, move |window, cx| {
                    entity.update(cx, |this, cx| this.open_settings_dialog(window, cx));
                });
            }
        }

        // 检查到远端仓库最新发布版的版本号大于本地版本时，弹出窗口提示手动下载更新
        if !self.update_available_dialog_opened {
            self.update_available_dialog_opened = true;
            cx.spawn_in(window, async move |this, cx| {
                this.update_in(cx, |state, window, cx| {
                    // GitHub 与 Gitee 的 release JSON 结构相同，依次尝试
                    const SOURCES: [&str; 2] = [
                        "https://gitee.com/api/v5/repos/YBKF/ali-wan3-tool/releases/latest",
                        "https://api.github.com/repos/YBKF/ali-wan3-tool/releases/latest",
                    ];

                    let Ok(local) = Version::parse(VERSION) else {
                        state.warn(format!("本地版本号无法解析：{VERSION}"), cx);
                        return;
                    };

                    let mut remote = None;
                    for (i, url) in SOURCES.iter().enumerate() {
                        let fetched = ureq::get(*url)
                            .call()
                            .map_err(|e| e.to_string())
                            .and_then(|mut r| {
                                r.body_mut()
                                    .read_json::<RepoVersion>()
                                    .map_err(|e| e.to_string())
                            })
                            .and_then(|repo| Version::try_from(repo).map_err(|e| e.to_string()));

                        match fetched {
                            Ok(version) => {
                                remote = Some(version);
                                break;
                            }
                            // 还有备用源时提示切换，最后一个源失败就直接报错
                            Err(e) if i + 1 < SOURCES.len() => {
                                state.warn(format!("检查更新：{e} 已切换至下一个源"), cx)
                            }
                            Err(e) => state.warn(format!("检查更新：{e}"), cx),
                        }
                    }

                    // 远端版本大于本地版本则弹出更新弹窗
                    if remote.is_some_and(|remote| remote > local) {
                        state.open_update_available_dialog(window, cx);
                    }
                })
                .ok();
            })
            .detach();
        }

        let p = ui::Palette::new(cx);

        let header = self.render_header(&p, cx);
        let params_panel = self.current_panel();
        let prompt = self.render_prompt(&p, cx);
        let result = self.render_result(&p, cx);
        let footer = self.render_footer(&p, cx);

        // 参数页按模型切换：每个模型有自己的实例，切换即换整页
        let mut content = v_flex().w_full().gap_4().p_5();
        if let Some(panel) = params_panel {
            content = content.child(panel);
        }
        content = content.child(prompt).child(result);

        v_flex()
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .child(header)
            .child(
                div()
                    .id("main-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(content),
            )
            .child(footer)
    }
}
