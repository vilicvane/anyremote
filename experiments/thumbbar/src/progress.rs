//! Observed progress state. Missing history is not a zero percentage.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    None,
    Indeterminate,
    Normal,
    Error,
    Paused,
}

impl State {
    pub fn from_flag(flag: u32) -> Option<Self> {
        match flag {
            0 => Some(Self::None),
            1 => Some(Self::Indeterminate),
            2 => Some(Self::Normal),
            4 => Some(Self::Error),
            8 => Some(Self::Paused),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Value {
    // Strings preserve u64 exactly in JSON consumers that use IEEE-754 numbers.
    #[serde(with = "decimal_u64")]
    pub completed: u64,
    #[serde(with = "decimal_u64")]
    pub total: u64,
}

mod decimal_u64 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// None means unknown; Some(State::None) means explicitly no progress.
    pub state: Option<State>,
    /// Numeric value observed in the current determinate phase.
    pub value: Option<Value>,
}

impl Progress {
    pub fn before_first_publication() -> Self {
        Self {
            state: Some(State::None),
            value: None,
        }
    }

    pub fn set_state(&mut self, flag: u32, succeeded: bool) {
        if !succeeded {
            return;
        }
        self.state = State::from_flag(flag);
        if matches!(self.state, None | Some(State::None | State::Indeterminate)) {
            self.value = None;
        }
    }

    pub fn set_value(&mut self, completed: u64, total: u64, succeeded: bool) {
        if !succeeded {
            return;
        }
        self.value = Some(Value { completed, total });
        if matches!(
            self.state,
            Some(State::None | State::Indeterminate | State::Normal)
        ) {
            self.state = Some(State::Normal);
        }
        // Error/Paused survive SetProgressValue. Missing history cannot rule out
        // either blocking state, so a late value alone leaves state unknown.
    }

    pub fn display_known(&self) -> bool {
        match self.state {
            Some(State::None | State::Indeterminate) => true,
            Some(_) => self.value.is_some_and(|v| v.total > 0),
            None => false,
        }
    }
}
