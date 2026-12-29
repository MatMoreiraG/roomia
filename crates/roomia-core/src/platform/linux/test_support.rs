use super::*;

/// The last exact mount of `path` in the wrapper: `--bind` or `--ro-bind`.
pub(super) fn mount_of<'a>(wrapper: &'a Command, path: &Path) -> Option<&'a std::ffi::OsStr> {
    let args: Vec<_> = wrapper.get_args().collect();
    args.windows(3)
        .filter(|mount| {
            (mount[0] == "--bind" || mount[0] == "--ro-bind")
                && mount[1] == path.as_os_str()
                && mount[2] == path.as_os_str()
        })
        .map(|mount| mount[0])
        .next_back()
}
