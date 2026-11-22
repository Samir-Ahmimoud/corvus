//! Constantes y utilidades compartidas de endurecimiento para el servidor Studio.

use std::path::PathBuf;

/// Límite máximo de archivo que se puede leer o escribir desde `/api/fs/*` (2 MiB).
pub const MAX_WEB_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Guard RAII para eliminar archivos temporales privados aunque ocurra un error en mitad de la operación.
pub struct TempFileGuard(pub PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
