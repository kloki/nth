//! What the three protocols' request bodies share.

/// `name` in the characters every protocol takes for a tool's name and a
/// call's id, `[A-Za-z0-9_-]`, each other one becoming `_`, and never
/// empty. A model may call a name no tool declares, such as `a.b.c`, and
/// a call id may come from another protocol's model, such as Kimi's
/// `functions.read:0`: replayed as they are, servers refuse the request.
/// A declared name is already in those characters, so it goes back as it
/// was.
pub(crate) fn safe_name(name: &str) -> String {
    if name.is_empty() {
        return "_".into();
    }
    name.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}
