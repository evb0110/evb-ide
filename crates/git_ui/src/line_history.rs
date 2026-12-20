mod loader;

use crate::commit_view::CommitView;
use buffer_diff::BufferDiff;
use editor::{
    Editor, HiddenDiffHunkRenderer, MultiBuffer, SoftWrap, SplittableEditor, ToggleSplitDiff,
    actions::ToggleSoftWrap,
};
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, Window, uniform_list,
};
use language::{Buffer, Language, Point};
use loader::History;
use project::git_store::Repository;
use std::{
    ops::{Range, RangeInclusive},
    sync::Arc,
};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Item, Toast, Workspace, item::ItemEvent, notifications::NotificationId};

fn selected_lines(range: Range<Point>) -> RangeInclusive<u32> {
    // Selecting a whole line also selects the newline immediately before the next row.
    let end = if range.end.column == 0 && range.end.row > range.start.row {
        range.end.row
    } else {
        range.end.row + 1
    };
    range.start.row + 1..=end
}

pub(super) fn open(
    workspace: &mut Workspace,
    _: &git::LineHistory,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().read(cx);
    let target = workspace.active_item_as::<Editor>(cx).and_then(|editor| {
        let state = editor.read(cx);
        if !project.is_local() || state.selections.count() != 1 {
            return None;
        }
        let buffer = state.buffer().read(cx).as_singleton()?;
        let (repository, path) = project
            .git_store()
            .read(cx)
            .repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)?;
        Some((editor, repository, path, buffer.read(cx).as_rope().clone()))
    });
    let Some((editor, repository, path, text)) = target else {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<LineHistory>(),
                "Select one range in a file from a local Git repository.",
            ),
            cx,
        );
        return;
    };
    let language = project.languages().language_for_name("Diff");
    let lines = editor.update(cx, |editor, cx| {
        selected_lines(
            editor
                .selections
                .newest_adjusted(&editor.display_snapshot(cx))
                .range(),
        )
    });
    let location = if lines.start() == lines.end() {
        lines.start().to_string()
    } else {
        format!("{}–{}", lines.start(), lines.end())
    };
    let title = format!(
        "History · {}:{location}",
        path.as_unix_str().rsplit('/').next().unwrap_or_default()
    );
    let description = format!("{}:{location}", path.as_unix_str());
    let workspace_handle = workspace.weak_handle();
    let view = cx.new(|cx: &mut Context<LineHistory>| {
        let weak_repository = repository.downgrade();
        let task = cx.spawn_in(window, async move |view, cx| {
            let result = loader::load(repository, path, text, lines, cx).await;
            let language = language.await.log_err();
            view.update_in(cx, |view, window, cx| {
                match result {
                    Ok(history) if !history.commits.is_empty() => {
                        view.language = language;
                        view.history = Some(history);
                        view.select(0, window, cx);
                    }
                    Ok(_) => view.status = "No commits changed these lines.".into(),
                    Err(error) => view.status = format!("{error:#}").into(),
                }
                cx.notify();
            })
            .log_err();
        });
        LineHistory {
            title: title.into(),
            description: description.into(),
            focus: cx.focus_handle(),
            repository: weak_repository,
            workspace: workspace_handle,
            history: None,
            language: None,
            status: "Finding commits that changed these lines…".into(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            patch: None,
            split: None,
            wrap_toggled: false,
            _load: task,
        }
    });
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

enum SplitPreview {
    Loading { _task: Task<()> },
    Ready(Entity<SplittableEditor>),
    Unavailable,
}

struct LineHistory {
    title: SharedString,
    description: SharedString,
    focus: FocusHandle,
    repository: WeakEntity<Repository>,
    workspace: WeakEntity<Workspace>,
    history: Option<History>,
    language: Option<Arc<Language>>,
    status: SharedString,
    selected: usize,
    scroll: UniformListScrollHandle,
    patch: Option<Entity<Editor>>,
    split: Option<SplitPreview>,
    wrap_toggled: bool,
    _load: Task<()>,
}

impl EventEmitter<ItemEvent> for LineHistory {}

impl Focusable for LineHistory {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for LineHistory {
    type Event = ItemEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitCommit).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.description.clone())
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

impl LineHistory {
    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(revision) = self
            .history
            .as_ref()
            .and_then(|history| history.commits.get(index))
        else {
            return;
        };
        if self.selected == index && self.patch.is_some() {
            return;
        }
        self.selected = index;
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(revision.patch.clone(), cx);
            buffer.set_language_async(self.language.clone(), cx);
            buffer
        });
        self.patch = Some(cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_read_only(true);
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            if self.wrap_toggled {
                editor.toggle_soft_wrap(&ToggleSoftWrap, window, cx);
            }
            highlight_patch(&mut editor, &revision.patch, cx);
            editor
        }));
        if self.split.is_some() {
            self.prepare_split(window, cx);
        }
        cx.notify();
    }

    fn set_split(&mut self, split: bool, window: &mut Window, cx: &mut Context<Self>) {
        if split == self.split.is_some() {
            return;
        }
        self.focus.focus(window, cx);
        if split {
            self.prepare_split(window, cx);
        } else {
            self.split = None;
        }
        cx.notify();
    }

    fn toggle_split(&mut self, _: &ToggleSplitDiff, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.set_split(self.split.is_none(), window, cx);
    }

    fn prepare_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(revision) = self
            .history
            .as_ref()
            .and_then(|history| history.commits.get(self.selected))
        else {
            return;
        };
        let Some((before, after)) = split_patch(&revision.patch) else {
            self.split = Some(SplitPreview::Unavailable);
            return;
        };
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(after, cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        let snapshot = buffer.read(cx).text_snapshot();
        let diff = cx.new(|cx| BufferDiff::new(&snapshot, None, None, cx));
        let update = diff.update(cx, |diff, cx| {
            diff.set_base_text(Some(before.into()), snapshot, cx)
        });
        // Replacing this task cancels a pending comparison if the user picks another commit.
        let task = cx.spawn_in(window, async move |view, cx| {
            update.await;
            view.update_in(cx, |view, window, cx| {
                let Some(workspace) = view.workspace.upgrade() else {
                    return;
                };
                let project = workspace.read(cx).project().clone();
                let multibuffer = cx.new(|cx| {
                    let mut multibuffer = MultiBuffer::singleton(buffer, cx);
                    multibuffer.add_diff(diff, cx);
                    multibuffer
                });
                let split = cx.new(|cx| {
                    let split = SplittableEditor::new_fixed_split(
                        multibuffer,
                        project,
                        workspace,
                        window,
                        cx,
                    );
                    split.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
                    split.update_editors(cx, |editor, cx| {
                        editor.set_read_only(true);
                        editor.set_show_gutter(false, cx);
                        editor.set_show_wrap_guides(false, cx);
                        editor.set_show_indent_guides(false, cx);
                    });
                    split
                });
                view.split = Some(SplitPreview::Ready(split));
                view.sync_split_wrap(cx);
                cx.notify();
            })
            .log_err();
        });
        self.split = Some(SplitPreview::Loading { _task: task });
    }

    fn toggle_wrap(
        &mut self,
        action: &ToggleSoftWrap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The commit list holds focus during keyboard navigation, and each revision gets a new editor.
        cx.stop_propagation();
        self.wrap_toggled = !self.wrap_toggled;
        if let Some(patch) = &self.patch {
            patch.update(cx, |editor, cx| editor.toggle_soft_wrap(action, window, cx));
        }
        self.sync_split_wrap(cx);
        cx.notify();
    }

    fn sync_split_wrap(&self, cx: &mut Context<Self>) {
        use language::language_settings::SoftWrap as WrapSetting;

        // The unified editor can have language-specific Diff settings.
        if let (Some(patch), Some(SplitPreview::Ready(split))) = (&self.patch, &self.split) {
            let mode = match patch.read(cx).soft_wrap_mode(cx) {
                SoftWrap::None => WrapSetting::None,
                SoftWrap::Bounded(_) => WrapSetting::Bounded,
                SoftWrap::EditorWidth | SoftWrap::GitDiff => WrapSetting::EditorWidth,
            };
            split.update(cx, |split, cx| {
                split.update_editors(cx, |editor, cx| editor.set_soft_wrap_mode(mode, cx));
            });
        }
    }

    fn open_commit(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(revision) = self
            .history
            .as_ref()
            .and_then(|history| history.commits.get(self.selected))
        {
            CommitView::open(
                revision.sha.clone(),
                self.repository.clone(),
                self.workspace.clone(),
                None,
                None,
                window,
                cx,
            );
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "up" => self.select(self.selected.saturating_sub(1), window, cx),
            "down" => self.select(self.selected + 1, window, cx),
            "enter" => self.open_commit(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(history) = &self.history else {
            return Vec::new();
        };
        let colors = cx.theme().colors();
        range
            .filter_map(|index| {
                let revision = history.commits.get(index)?;
                let selected = index == self.selected;
                Some(
                    v_flex()
                        .id(("line-revision", index))
                        .w_full()
                        .h_12()
                        .justify_center()
                        .px_2()
                        .overflow_hidden()
                        .border_l_2()
                        .border_color(if selected {
                            colors.text_accent
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .when(selected, |row| row.bg(colors.element_selected))
                        .when(!selected, |row| {
                            row.hover(|row| row.bg(colors.element_hover))
                        })
                        .child(
                            Label::new(revision.subject.clone())
                                .truncate()
                                .weight(gpui::FontWeight::MEDIUM),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(
                                    Label::new(revision.author.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                                .child(
                                    Label::new(revision.date.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .flex_none(),
                                ),
                        )
                        .tooltip(Tooltip::text(format!(
                            "{}\n{} · {}",
                            revision.subject, revision.author, revision.sha
                        )))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.focus.focus(window, cx);
                            view.select(index, window, cx);
                        }))
                        .into_any_element(),
                )
            })
            .collect()
    }
}

fn split_patch(patch: &str) -> Option<(String, String)> {
    // A partial hunk could make missing additions look like deletions.
    if patch.ends_with("\n… Patch truncated") {
        return None;
    }
    let mut before = String::new();
    let mut after = String::new();
    let mut lines = patch
        .lines()
        .skip_while(|line| !line.starts_with("@@ "))
        .peekable();
    lines.peek()?;
    while let Some(line) = lines.next() {
        // Retain the original file coordinates, including gaps between disjoint hunks.
        let (left, right) = if line.starts_with("@@ ") {
            (Some(line), Some(line))
        } else if let Some(text) = line.strip_prefix('-') {
            (Some(text), None)
        } else if let Some(text) = line.strip_prefix('+') {
            (None, Some(text))
        } else {
            let text = line.strip_prefix(' ')?;
            (Some(text), Some(text))
        };
        let no_newline = lines.next_if(|line| line.starts_with("\\ ")).is_some();
        for (side, text) in [(&mut before, left), (&mut after, right)] {
            if let Some(text) = text {
                side.push_str(text);
                if !no_newline {
                    side.push('\n');
                }
            }
        }
    }
    Some((before, after))
}

fn highlight_patch(editor: &mut Editor, patch: &str, cx: &mut Context<Editor>) {
    struct Added;
    struct Removed;
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let mut lines = patch.lines().enumerate().peekable();
    // File headers also start with + and -. Only paint changes inside a hunk.
    while let Some((_, line)) = lines.next() {
        if line.starts_with("@@") {
            break;
        }
    }
    while let Some((start, line)) = lines.next() {
        let Some(sign @ (b'+' | b'-')) = line.as_bytes().first().copied() else {
            continue;
        };
        // Include every wrapped display row of the final line in this run.
        let mut end = Point::new(start as u32, line.len() as u32);
        while let Some((index, line)) =
            lines.next_if(|(_, line)| line.as_bytes().first() == Some(&sign))
        {
            end = Point::new(index as u32, line.len() as u32);
        }
        let start = snapshot.anchor_before(Point::new(start as u32, 0));
        let end = snapshot.anchor_after(end);
        if sign == b'+' {
            editor.highlight_rows::<Added>(
                start..end,
                |cx| cx.theme().colors().editor_diff_hunk_added_background,
                Default::default(),
                cx,
            );
        } else {
            editor.highlight_rows::<Removed>(
                start..end,
                |cx| cx.theme().colors().editor_diff_hunk_deleted_background,
                Default::default(),
                cx,
            );
        }
    }
}

impl Render for LineHistory {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let root = v_flex()
            .size_full()
            .track_focus(&self.focus)
            .capture_action(cx.listener(Self::toggle_wrap))
            .capture_action(cx.listener(Self::toggle_split))
            .on_key_down(cx.listener(Self::key_down))
            .bg(colors.editor_background);
        let Some(history) = &self.history else {
            return root
                .p_4()
                .gap_2()
                .child(Label::new(self.description.clone()).truncate_start())
                .child(Label::new(self.status.clone()).color(Color::Muted));
        };
        let count = history.commits.len();
        let count_label = if history.truncated {
            format!("Latest {count} commits")
        } else if count == 1 {
            "1 commit".to_string()
        } else {
            format!("{count} commits")
        };
        let layout_controls = h_flex()
            .gap_1()
            .child(
                IconButton::new("line-history-unified", IconName::DiffUnified)
                    .aria_label("Unified")
                    .toggle_state(self.split.is_none())
                    .tooltip(Tooltip::text("Unified"))
                    .on_click(cx.listener(|view, _, window, cx| view.set_split(false, window, cx))),
            )
            .child(
                IconButton::new("line-history-split", IconName::DiffSplit)
                    .aria_label("Split")
                    .toggle_state(self.split.is_some())
                    .tooltip(Tooltip::text("Split Side by Side"))
                    .on_click(cx.listener(|view, _, window, cx| view.set_split(true, window, cx))),
            );
        let header = h_flex()
            .h_9()
            .flex_none()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .child(
                Icon::new(IconName::GitCommit)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(self.description.clone())
                    .truncate_start()
                    .flex_1(),
            )
            .child(layout_controls)
            .when_some(self.patch.as_ref(), |header, patch| {
                let wrapped = matches!(
                    patch.read(cx).soft_wrap_mode(cx),
                    SoftWrap::EditorWidth | SoftWrap::Bounded(_)
                );
                let label = if wrapped {
                    "Turn Line Wrap Off"
                } else {
                    "Turn Line Wrap On"
                };
                header.child(
                    IconButton::new("toggle-line-wrap", IconName::TextWrap)
                        .aria_label(label)
                        .toggle_state(wrapped)
                        .tooltip(Tooltip::for_action_title(label, &ToggleSoftWrap))
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_wrap(&ToggleSoftWrap, window, cx)
                        })),
                )
            })
            .when_some(history.commits.get(self.selected), |header, revision| {
                let sha = revision.sha.clone();
                header
                    .child(
                        Label::new(sha.chars().take(8).collect::<String>())
                            .buffer_font(cx)
                            .size(LabelSize::Small),
                    )
                    .child(
                        IconButton::new("copy-line-revision", IconName::Copy)
                            .tooltip(Tooltip::text("Copy Revision Number"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(sha.clone()))
                            }),
                    )
                    .child(
                        Button::new("open-line-commit", "Open Commit")
                            .label_size(LabelSize::Small)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.open_commit(window, cx)),
                            ),
                    )
            });
        let sidebar = v_flex()
            .w(px(292.))
            .max_w(gpui::relative(0.42))
            .flex_none()
            .h_full()
            .bg(colors.panel_background)
            .border_r_1()
            .border_color(colors.border)
            .child(
                h_flex()
                    .px_2()
                    .h_7()
                    .flex_none()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        Label::new(count_label)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                uniform_list(
                    "line-commits",
                    count,
                    cx.processor(|view, range, _, cx| view.rows(range, cx)),
                )
                .track_scroll(&self.scroll)
                .flex_1(),
            );
        root.child(header)
            .child(h_flex().flex_1().min_h_0().child(sidebar).child(
                v_flex().flex_1().min_w_0().h_full().map(|body| {
                    match &self.split {
                        Some(SplitPreview::Ready(split)) => body.child(split.clone()),
                        Some(SplitPreview::Loading { .. }) => body
                            .p_2()
                            .child(Label::new("Comparing lines…").color(Color::Muted)),
                        Some(SplitPreview::Unavailable) => body
                            .child(
                                Label::new("Incomplete patch. Showing unified view.")
                                    .color(Color::Muted),
                            )
                            .children(self.patch.clone()),
                        None => body.children(self.patch.clone()),
                    }
                }),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn context_menu_previews_revisions_for_the_exact_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::commit_operations::tests::{
            commit_file, create_repository, init_test, wait_for,
        };
        use util::test::TempTree;

        init_test(cx);
        cx.update(|cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.soft_wrap =
                        Some(language::language_settings::SoftWrap::EditorWidth);
                });
            });
        });
        cx.executor().allow_parking();
        let tree = TempTree::new(serde_json::json!({}));
        let root = tree.path();
        create_repository(root);
        commit_file(
            root,
            "lines.txt",
            "before\noriginal\nafter\n",
            "First version",
        );
        commit_file(
            root,
            "lines.txt",
            "before\nupdated\nafter\n",
            "Update middle",
        );
        commit_file(
            root,
            "lines.txt",
            "before\nupdated\nother\n",
            "Edit next line",
        );
        let project =
            project::Project::test(fs::RealFs::new(None, cx.executor()), [root], cx).await;
        // Workspace actions are installed on the MultiWorkspace dispatch tree.
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        wait_for(cx, |cx| project.read(cx).active_repository(cx));
        let file = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.register_action(super::open);
                workspace.open_abs_path(root.join("lines.txt"), Default::default(), window, cx)
            })
            .await
            .expect("open fixture");
        let editor = file.downcast::<Editor>().expect("file editor");
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(1, 0)..Point::new(2, 0)]);
            });
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        let menu = std::rc::Rc::new(std::cell::OnceCell::new());
        let _observer = cx.update(|_, cx| {
            let menu = menu.clone();
            cx.observe_new::<ui::ContextMenu>(move |_, _, cx| {
                menu.get_or_init(|| cx.entity());
            })
        });
        cx.dispatch_action(editor::actions::OpenContextMenu);
        // The mouse menu defers focus until its deferred element has been drawn.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert!(cx.update(|window, cx| editor.read(cx).mouse_menu_is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::SelectPrevious);
        cx.update(|_, cx| {
            let menu = menu.get().expect("editor menu").read(cx);
            let labels = menu.item_labels();
            assert_eq!(
                menu.selected_index()
                    .and_then(|index| labels.get(index))
                    .and_then(|label| label.as_deref()),
                Some("Show History for Selection"),
                "{labels:?}"
            );
        });
        cx.dispatch_action(menu::Confirm);
        let view = cx
            .update(|_, cx| workspace.read(cx).active_item_as::<LineHistory>(cx))
            .expect("the menu should open line history");
        let patch = wait_for(cx, |cx| view.read(cx).patch.clone());
        cx.update(|_, cx| {
            let view = view.read(cx);
            assert_eq!(view.description.as_ref(), "lines.txt:2");
            assert_eq!(view.history.as_ref().expect("history").commits.len(), 2);
            assert!(patch.read(cx).read_only(cx));
            let text = patch.read(cx).buffer().read(cx).snapshot(cx).text();
            assert!(text.contains("-original\n+updated"));
            assert!(!text.contains("other"));
        });
        assert!(
            cx.update(|_, cx| matches!(patch.read(cx).soft_wrap_mode(cx), SoftWrap::EditorWidth))
        );
        cx.dispatch_action(ToggleSoftWrap);
        assert!(cx.update(|_, cx| matches!(patch.read(cx).soft_wrap_mode(cx), SoftWrap::None)));
        let ready_split = |cx: &App| match &view.read(cx).split {
            Some(SplitPreview::Ready(split)) => Some(split.clone()),
            Some(SplitPreview::Loading { .. }) => None,
            _ => panic!("expected a split comparison"),
        };
        let split_button = cx.debug_bounds("ICON-DiffSplit").expect("split button");
        cx.simulate_click(split_button.center(), Default::default());
        let split = wait_for(cx, ready_split);
        cx.update(|_, cx| {
            let split = split.read(cx);
            let before = split.lhs_editor().expect("left pane").read(cx);
            let after = split.rhs_editor().read(cx);
            for editor in [before, after] {
                assert!(editor.read_only(cx));
                assert!(matches!(editor.soft_wrap_mode(cx), SoftWrap::None));
            }
            let left = before.buffer().read(cx).snapshot(cx).text();
            let right = after.buffer().read(cx).snapshot(cx).text();
            assert!(
                left.contains("original") && !left.contains("updated"),
                "{left}"
            );
            assert!(
                right.contains("updated") && !right.contains("original"),
                "{right}"
            );
        });
        cx.simulate_keystrokes("down");
        let split = wait_for(cx, ready_split);
        cx.update(|window, cx| {
            let split = split.read(cx);
            let after = split.rhs_editor().read(cx);
            let text = after.buffer().read(cx).snapshot(cx).text();
            assert!(
                text.contains("original") && !text.contains("updated"),
                "{text}"
            );
            after.focus_handle(cx).focus(window, cx);
        });
        cx.dispatch_action(ToggleSoftWrap);
        cx.update(|_, cx| {
            let split = split.read(cx);
            for editor in [split.lhs_editor().expect("left pane"), split.rhs_editor()] {
                assert!(matches!(
                    editor.read(cx).soft_wrap_mode(cx),
                    SoftWrap::EditorWidth
                ));
            }
        });
        cx.dispatch_action(ToggleSoftWrap);
        let unified_button = cx.debug_bounds("ICON-DiffUnified").expect("unified button");
        cx.simulate_click(unified_button.center(), Default::default());
        assert!(cx.update(|_, cx| view.read(cx).split.is_none()));
        cx.dispatch_action(ToggleSplitDiff);
        cx.dispatch_action(ToggleSplitDiff);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| view.read(cx).split.is_none()));
        cx.update(|_, cx| {
            let view = view.read(cx);
            let earlier = view.patch.as_ref().expect("earlier revision");
            assert!(matches!(
                earlier.read(cx).soft_wrap_mode(cx),
                SoftWrap::None
            ));
            let text = earlier.read(cx).buffer().read(cx).snapshot(cx).text();
            assert!(text.contains("+original"));
            assert!(!text.contains("updated"));
            assert_eq!(
                editor.read(cx).buffer().read(cx).snapshot(cx).text(),
                "before\nupdated\nother\n"
            );
        });
        let earlier = cx.update(|window, cx| {
            let earlier = view.read(cx).patch.clone().expect("earlier revision");
            earlier.focus_handle(cx).focus(window, cx);
            earlier
        });
        cx.dispatch_action(ToggleSoftWrap);
        assert!(
            cx.update(|_, cx| matches!(earlier.read(cx).soft_wrap_mode(cx), SoftWrap::EditorWidth))
        );
    }

    #[test]
    fn split_preserves_context_and_coordinates_across_hunks() {
        let patch = "--- a/file\n+++ b/file\n@@ -2,2 +2,2 @@\n shared\n---old\n+++néw\n@@ -9 +9 @@\n-x\n+y\n\\ No newline at end of file";
        let (before, after) = split_patch(patch).expect("two hunks");
        assert_eq!(before, "@@ -2,2 +2,2 @@\nshared\n--old\n@@ -9 +9 @@\nx\n");
        assert_eq!(after, "@@ -2,2 +2,2 @@\nshared\n++néw\n@@ -9 +9 @@\ny");
        assert!(split_patch(&format!("{patch}\n… Patch truncated")).is_none());
        assert!(split_patch("--- a/file\n+++ b/file").is_none());
    }

    #[test]
    fn inclusive_range_excludes_the_next_line_at_column_zero() {
        assert_eq!(selected_lines(Point::new(3, 4)..Point::new(6, 0)), 4..=6);
        assert_eq!(selected_lines(Point::new(3, 4)..Point::new(6, 1)), 4..=7);
        assert_eq!(selected_lines(Point::new(3, 0)..Point::new(3, 0)), 4..=4);
    }
}
