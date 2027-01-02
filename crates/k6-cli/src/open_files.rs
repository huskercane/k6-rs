//! Room for one connection per VU. Every connection counts towards the limit on open
//! files, and systems commonly set that to 1,024 or less unless a program raises it.

/// Files that the process needs besides connections, such as those of its threads.
const RESERVED: u64 = 100;

/// Raises the limit as far as the system allows. Returns a warning if that is too low
/// for `max_vus`.
///
/// Programs started after this inherit the limit, and some old ones cannot handle a
/// high one. So call it after running the commands in environment files.
#[cfg(unix)]
pub fn prepare(max_vus: u32) -> Option<String> {
    let limit = rlimit::increase_nofile_limit(u64::MAX)
        .or_else(|_| rlimit::Resource::NOFILE.get_soft())
        .ok()?;
    let needed = u64::from(max_vus) + RESERVED;
    (limit < needed).then(|| {
        format!(
            "warning: this process can open only {limit} files, which may be too few for \
             connections of {max_vus} VUs. Requests over the limit fail. Raise the hard \
             limit to at least {needed}, for example with `ulimit -n`."
        )
    })
}

/// Windows has no such limit on sockets.
#[cfg(not(unix))]
pub fn prepare(_max_vus: u32) -> Option<String> {
    None
}
