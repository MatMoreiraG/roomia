Applications want one effective TOML configuration from a base file and package drop-ins.
Add dirs.load_config(name) on PlatformDirs instances and platformdirs.load_config(name, **options)
using the normal PlatformDirs constructor options. Return a fresh dict each call.
Accept a string or text PathLike relative filename, including nested paths. Apply the existing
find_config_files path validation and also reject empty or dot-only paths.

Use iter_config_paths precedence (user highest), including all configured sites even if multipath
is false. Read roots from lowest to highest precedence. Within EACH root read the regular file
at name first, then regular files directly inside the sibling directory named <filename>.d whose
names end in lowercase .toml, sorted by filename ascending. Include fragments even when there
is no base file. Equally named fragments from different roots both contribute. Ignore missing
locations and non-files. Never create directories, even with ensure_exists. Preserve instance options.

Use standard TOML semantics. Merge tables recursively when both values are tables, otherwise
replace the whole value including arrays. Propagate tomllib.TOMLDecodeError for malformed input.
Keep existing APIs working. Use only Python 3.11+ standard library.
