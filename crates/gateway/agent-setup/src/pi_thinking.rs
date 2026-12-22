//! Port of `gateway/agent-setup/shared/src/pi-thinking.ts`.

use floway_upstream_shared::model::Reasoning;

/// Pi's slots in its order, each with the effort it stands for upstream.
/// `None` hides a slot, while one left out would have Pi's own default.
/// <https://github.com/earendil-works/pi/blob/1cedd32724abfcb0915f76cc61b6827e2c16dbad/packages/ai/src/models.ts#L1222-L1255>
pub const PI_THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiThinkingLevelMap([Option<String>; PI_THINKING_LEVELS.len()]);

/// A model has more efforts than Pi has slots.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Pi cannot represent all reasoning efforts for model {0}")]
pub struct TooManyEffortsError(String);

fn slot_of(level: &str) -> Option<usize> {
    PI_THINKING_LEVELS.iter().position(|known| *known == level)
}

impl PiThinkingLevelMap {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, Option<&str>)> {
        PI_THINKING_LEVELS.into_iter().zip(self.0.iter().map(Option::as_deref))
    }

    fn slot(&mut self, level: &str) -> &mut Option<String> {
        &mut self.0[slot_of(level).expect("a level of Pi's")]
    }

    fn set(&mut self, level: &str, effort: &str) {
        *self.slot(level) = Some(effort.to_owned());
    }

    /// Puts an effort that Pi has no name for into a free slot.
    fn assign(&mut self, effort: &str, preferred: Option<&str>) -> bool {
        let order = ["low", "medium", "high", "minimal", "xhigh", "max"];
        let mut slots = preferred.into_iter().chain(order);
        let Some(free) = slots.find(|level| self.slot(level).is_none()) else {
            return false;
        };
        self.set(free, effort);
        true
    }

    /// `piThinkingLevelMap`.
    pub fn new(reasoning: Option<&Reasoning>, model_id: &str) -> Result<Self, TooManyEffortsError> {
        let mut map = Self::default();
        let Some(reasoning) = reasoning else {
            map.set("off", "off");
            return Ok(map);
        };
        let can_disable = reasoning.can_disable == Some(true);
        let is_adaptive = reasoning.adaptive == Some(true);
        if let Some(effort) = &reasoning.effort
            && !effort.supported.is_empty()
        {
            let mut custom: Vec<&str> = Vec::new();
            for level in effort.supported.iter().map(String::as_str) {
                match slot_of(level) {
                    Some(0) => {}
                    Some(_) => map.set(level, level),
                    None if custom.contains(&level) => {}
                    None => custom.push(level),
                }
            }
            let default = effort.default.as_str();
            let mut fits = !custom.contains(&default) || map.assign(default, Some("medium"));
            for effort in custom.into_iter().filter(|effort| *effort != default) {
                fits = fits && map.assign(effort, None);
            }
            if !fits {
                return Err(TooManyEffortsError(model_id.to_owned()));
            }
            if can_disable {
                let has_switch = reasoning.budget_tokens.is_some() || is_adaptive;
                map.set("off", if has_switch { "off" } else { "none" });
            }
            return Ok(map);
        }
        if reasoning.budget_tokens.is_some() {
            for level in ["minimal", "low", "medium", "high"] {
                map.set(level, level);
            }
        } else if is_adaptive {
            map.set("high", "high");
        } else {
            map.set("off", "off");
        }
        if can_disable {
            map.set("off", "off");
        }
        Ok(map)
    }
}
