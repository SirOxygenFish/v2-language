# V2's Python worker starts here (INTERNALS 14.1, 14.3): it runs py.py, which V2 wrote next to
# this file, from the code a run of this V2 compiled with this Python before, kept in V2's
# owner-only cache, so py.py's 2,000 lines aren't compiled again at every start. A cache that
# can't be read or written only costs the compile. py.py sees itself as the script: __file__ and
# sys.argv[0] are what Python made them, with py.py's name.
import sys, marshal

# V2 writes the cache file's name here, up to this Python's part (b"": nothing is cached).
CACHE = b""


def __v2_boot():
    import os
    from _frozen_importlib_external import MAGIC_NUMBER

    # Only the name changes: a temp path with "link/.." must still lead where the kernel goes.
    src = os.path.join(os.path.dirname(__file__), "py.py")
    sys.argv[0] = os.path.join(os.path.dirname(sys.argv[0]), "py.py")
    path = b""
    if CACHE:
        # The code also depends on the optimization level (-O, -OO) and the column ranges
        # (-X no_debug_ranges): a file for each, as Python keeps .opt-1 and .opt-2 apart.
        positions = getattr((lambda: 0).__code__, "co_positions", None)
        path = b"%s-%s%s%s.code" % (
            CACHE,
            MAGIC_NUMBER.hex().encode(),
            b"-opt%d" % sys.flags.optimize if sys.flags.optimize else b"",
            b"-noranges" if positions and all(p[2] is None for p in positions()) else b"",
        )
    code = None
    if path:
        try:
            with open(path, "rb") as f:
                code = marshal.load(f)
        except Exception:
            code = None
        if not isinstance(code, type(__v2_boot.__code__)):
            code = None
        else:
            # Compiled in another run's folder: its frames name this run's py.py, as importlib
            # renames a moved .pyc's.
            import _imp

            _imp._fix_co_filename(code, src)
    if code is None:
        with open(src, "rb") as f:
            code = compile(f.read(), src, "exec", dont_inherit=True)
        if path:
            # A start killed before its rename left its .tmp file: a miss removes those more
            # than a day old, as 15.6 does for builds (a younger one may still be written).
            folder = os.path.dirname(path)
            try:
                import time

                old = time.time() - 86400
                for name in os.listdir(folder):
                    if name.endswith(b".tmp"):
                        try:
                            if os.lstat(os.path.join(folder, name)).st_mtime < old:
                                os.remove(os.path.join(folder, name))
                        except OSError:
                            pass
            except OSError:
                pass
            # Filled only by a rename, from a file of this process's own, owner-only.
            tmp = b"%s.%d.tmp" % (path, os.getpid())
            try:
                fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(fd, "wb") as f:
                    marshal.dump(code, f)
                os.replace(tmp, path)
            except OSError:
                try:
                    os.remove(tmp)
                except OSError:
                    pass
    return code, src


__v2_code, __file__ = __v2_boot()
del __v2_boot
exec(__v2_code)
