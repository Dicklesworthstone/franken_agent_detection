//! User-entered shell mode is a separate ConversationTurnStructure variant.
//! Field layout: https://docs.rs/omp-llm-cursor/latest/src/omp_llm_cursor/wire.rs.html

use super::{Fields, NormalizedMessage, Read, Result, json, message};

pub(super) fn turn(
    read: &mut Read<'_>,
    fields: &Fields<'_>,
    messages: &mut Vec<NormalizedMessage>,
) -> Result<()> {
    for reference in fields.all(1).filter(|v| !v.is_empty()) {
        let node = read.node(reference, |f| f.text(1).is_some())?;
        if let Some(command) = Fields::parse(&node)?.text(1) {
            messages.push(message("user", Some("shell"), command, None));
        }
    }
    for reference in fields.all(2).filter(|v| !v.is_empty()) {
        let node = read.node(reference, |f| {
            f.text(1).is_some() || f.text(2).is_some() || f.int(3).is_some()
        })?;
        let output = Fields::parse(&node)?;
        // A referenced, empty ShellOutput is a completed silent command.
        // Proto3 omits its default int32 exit code of zero.
        let code = output.int(3).unwrap_or_default() as i32;
        let content = match (output.text(1), output.text(2)) {
            (Some(stdout), Some(stderr)) => {
                let sep = if stdout.ends_with('\n') { "" } else { "\n" };
                format!("{stdout}{sep}{stderr}")
            }
            (Some(text), None) | (None, Some(text)) => text.to_owned(),
            (None, None) => format!("Shell exited with code {code}"),
        };
        let mut result = message("tool", Some("shell"), content, None);
        result.extra = json!({"exit_code": code});
        messages.push(result);
    }
    Ok(())
}
