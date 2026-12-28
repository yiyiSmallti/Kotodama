//! A progress check and a temporary question have different lifetimes.
//! Only an intact task can survive them. Never carry an input, an approval
//! or a screen coordinate across a pause.
use super::{
    aside, context, recall, InputSource, ModelOutput, Outcome, Phase, Session, VideoFrame,
};
use std::sync::Arc;

pub(super) const RETURN: &str = "任务已暂停。原任务已保留。核对画面后说「继续」即可接着做。";
const UNCERTAIN: &str = "任务已暂停。上一步可能只执行了一部分。核对画面后说「继续」。";

impl Session {
    // No action is cancelled to answer a typed status query. The caller
    // uses a separate control message, so a late reply can never start work.
    pub(super) fn progress_text(&self) -> String {
        let task = self.aside.as_deref().unwrap_or(&self.dialogue);
        if !task.can_resume() || !(self.continuing || self.resumable) {
            return "当前没有可报告进度的任务。".into();
        }
        let (done, unknown) = task.tally();
        let more = if unknown != 0 {
            format!("另有 {unknown} 步结果待核对。")
        } else if matches!(self.phase, Phase::Acting { .. }) {
            "正在等下一步的回执。".to_owned()
        } else {
            String::new()
        };
        format!("已收到 {done} 步操作的成功回执。{more}")
    }

    pub(super) fn report_progress(
        &mut self,
        source: InputSource,
        paused: bool,
        out: &mut Vec<ModelOutput>,
    ) {
        let text = self.progress_text();
        // Speak only the local count, never the original request, screen
        // contents or an explanation copied from a model.
        let report = if self.spoken && self.dialogue.can_resume() {
            let (done, unknown) = self.dialogue.tally();
            let detail = if unknown > 0 {
                "还有操作需要核对。"
            } else {
                ""
            };
            super::voice::answer(&format!("已执行 {done} 步。{detail}"), false)
        } else {
            None
        };
        out.push(ModelOutput::Text {
            text,
            is_final: true,
        });
        let uncertain = self.dialogue.tally().1 != 0;
        if !self.dialogue.can_resume() {
            self.stop("请重新说明任务。", out);
        } else if paused
            || uncertain
            || self.teaching
            || self.dialogue.guidance
            || crate::safety::review_goal(&self.dialogue.latest_request().to_ascii_lowercase())
        {
            self.narration = report;
            self.pause_for_review(out, if uncertain { UNCERTAIN } else { RETURN });
        } else {
            self.progress_voice = report;
            // Never reinstate an old proposal. Reassess the active goal as
            // it stood before the question, with its original step count.
            self.dialogue.remember("The user asked for progress only. The local status has been shown. Reassess remaining work on this new screen without repeating completed actions.".into());
            self.require_frame_after_input(source);
            self.need_frame();
        }
    }

    pub(super) fn restore_task(&mut self) -> bool {
        self.recall_frame = None;
        if let Some(task) = self.aside.take() {
            self.dialogue = *task;
            return true;
        }
        false
    }

    pub(super) fn ask_separately(
        &mut self,
        text: &str,
        active: bool,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<bool> {
        let past = recall::requested(text);
        if !past && (!active || aside::question(text).is_none()) {
            return Ok(false);
        }
        if active && !self.dialogue.can_resume() {
            self.stop("上一步涉及敏感信息，已停手。请重新提问。", out);
            return Ok(true);
        }
        // Isolate a read-only question from the task, even if the latter was
        // itself a tutorial. Never include it in the new provider request.
        let question = self.dialogue.fresh_question(text)?;
        let old = std::mem::replace(&mut self.dialogue, question);
        if active {
            self.aside = Some(Box::new(old));
        }
        self.continuing = true;
        self.steps = 0;
        self.stale = 0;
        if past {
            if !self.visual_recall || !self.dialogue.can_resume() {
                self.local_reply(
                    "没有可用的历史画面。需要先在直连设置中开启「画面回顾」。",
                    out,
                );
                return Ok(true);
            }
            self.take_latest();
            self.recall_frame = self
                .latest
                .as_ref()
                .and_then(|(frame, _)| self.perception.recall(frame));
            if self.recall_frame.is_none() {
                self.local_reply("这段时间没有找到可核实的历史画面。", out);
                return Ok(true);
            }
        }
        self.need_frame();
        Ok(true)
    }
}

// Run on the blocking provider worker. The history path transmits at most
// one earlier screen, and only after an explicit request. OCR is a veto,
// never authority to interact with a target or to retrieve another frame.
pub(super) fn allow_history(image: &Arc<VideoFrame>) -> bool {
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    super::vision::labels(image, &SLOT).is_some_and(|lines| {
        !lines.is_empty()
            && lines.len() < 4096
            && lines
                .iter()
                .all(|line| !context::private(&line.text) && !line.text.contains('@'))
    })
}
