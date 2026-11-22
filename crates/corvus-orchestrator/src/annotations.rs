//! Formateo determinista de anotaciones humanas sobre diffs para reenviar feedback al agente.

use corvus_core::DiffAnnotation;

/// Filtra anotaciones no resueltas, las ordena determinísticamente por `(file_path, line, created_at)`
/// y genera un prompt estructurado en español agrupado por archivo.
#[must_use]
pub fn format_review_prompt(annotations: &[DiffAnnotation]) -> String {
    let mut pending: Vec<&DiffAnnotation> =
        annotations.iter().filter(|ann| !ann.resolved).collect();

    if pending.is_empty() {
        return String::new();
    }

    pending.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut out = String::from(
        "Se han registrado las siguientes anotaciones de revisión sobre el diff actual del worktree.\n\
         Aplica todas las correcciones solicitadas directamente en los archivos correspondientes y verifica en el sandbox que los tests existentes sigan pasando sin regresiones:\n",
    );

    let mut current_file: Option<&str> = None;
    for ann in pending {
        if current_file != Some(ann.file_path.as_str()) {
            out.push_str(&format!("\n### `{}`\n", ann.file_path));
            current_file = Some(ann.file_path.as_str());
        }
        out.push_str(&format!("- Línea {}: {}\n", ann.line, ann.comment.trim()));
    }

    out.push_str(
        "\nPor favor, aplica estos cambios en el worktree sin romper la suite de tests y resume las modificaciones realizadas.",
    );
    out
}
