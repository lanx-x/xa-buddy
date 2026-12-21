//! Prepared voice-turn execution plan.
//!
//! Voice responses are expanded through skill orchestration first, then classified
//! once into either an ordered action sequence or a realtime audio-session owner.
//! This keeps `main.rs` from inferring special actions from raw vector shapes and
//! ensures direct and `invoke_skill` origins share the same permission path.

use anyhow::Result;
use xa_skill_protocol::{VoiceAction, VoiceInvokeRequest};

use crate::skills::{SkillAccess, SkillManager};
use crate::speaker::OwnedAction;

pub enum VoicePlan {
    Actions(Vec<OwnedAction>),
    Realtime { owner: SkillAccess },
}

impl VoicePlan {
    pub async fn prepare(
        skills: &SkillManager,
        caller: &SkillAccess,
        actions: Vec<VoiceAction>,
        request: &VoiceInvokeRequest,
    ) -> Result<Self> {
        let mut steps = skills
            .expand_voice_actions(caller, actions, request)
            .await?;
        if steps.len() == 1 && matches!(steps[0].action, VoiceAction::OpenAudioSession {}) {
            let owner = steps.remove(0).access;
            Ok(Self::Realtime { owner })
        } else {
            Ok(Self::Actions(steps))
        }
    }
}
