use crate::{Error, Result};
use same_file::Handle;
use std::fs::{self, Metadata};
use std::io;
use std::path::Path;
use tempfile::{Builder, NamedTempFile, TempPath};

pub(crate) struct Existing {
    handle: Handle,
    metadata: Metadata,
}

pub(crate) fn existing(path: &Path, protected: &[Handle]) -> Result<Option<Existing>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("出力先を確認できません。", e)),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::new(
            "出力先と同じ名前の通常ファイル以外の項目があります。",
        ));
    }
    let handle = Handle::from_path(path).map_err(|e| Error::io("出力先を確認できません。", e))?;
    if protected.contains(&handle) {
        return Err(Error::new("入力ファイルそのものには上書きできません。"));
    }
    Ok(Some(Existing { handle, metadata }))
}

pub(crate) fn temporary(folder: &Path) -> Result<NamedTempFile> {
    Builder::new()
        .prefix(".wavframe-")
        .suffix(".tmp")
        .tempfile_in(folder)
        .map_err(|e| {
            Error::io(
                format!(
                    "出力フォルダに一時ファイルを作成できません：{}",
                    folder.display()
                ),
                e,
            )
        })
}

pub(crate) fn commit(
    temp: TempPath,
    path: &Path,
    approved: Option<Existing>,
    protected: &[Handle],
) -> Result<()> {
    let now = existing(path, protected)?;
    match (approved, now) {
        (None, None) => temp.persist_noclobber(path),
        (Some(before), Some(after))
            if before.handle == after.handle
                && before.metadata.len() == after.metadata.len()
                && before.metadata.modified().ok() == after.metadata.modified().ok() =>
        {
            // Close our inspection handles before replacing the destination on Windows.
            drop(before);
            drop(after);
            // tempfile uses MoveFileExW(MOVEFILE_REPLACE_EXISTING) on Windows.
            // The old file remains in place if replacement fails.
            temp.persist(path)
        }
        _ => {
            return Err(Error::new(
                "処理中に出力先が変わったため、保存を中止しました。",
            ))
        }
    }
    .map_err(|e| Error::io("一時ファイルを最終ファイル名に移せません。", e.error))
}
