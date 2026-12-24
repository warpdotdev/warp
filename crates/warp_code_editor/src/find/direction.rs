use serde::Serialize;

#[derive(Debug, Copy, Clone, PartialEq, Serialize)]
pub enum FindDirection {
    Up,
    Down,
}
