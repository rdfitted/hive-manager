"""Replay the committed credential-free GitHub gate; attest only a clean PR head."""
import argparse
import atexit
import hashlib
import json
import math
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIND_ERRORS = ('only one usage of each socket address', 'address already in use',
               'forbidden by its access permissions')
DEFAULT_MIN_FREE_GB = 20.0
DEFAULT_HARD_MIN_FREE_GB = 10.0
_ACTIVE_CHILDREN = set()
_PROCESS_JOBS = {}
_IN_REPLAY_WORKER = False


def _attach_windows_job(proc):
    """Assign a Windows child process to a kill-on-close Job Object so descendants die even after the leader exits."""
    if os.name != 'nt' or not hasattr(proc, '_handle'):
        return None
    try:
        handle = int(proc._handle)
    except (TypeError, ValueError):
        return None
    try:
        import ctypes
        import ctypes.wintypes as wt

        class _IoCounters(ctypes.Structure):
            _fields_ = [(n, ctypes.c_uint64) for n in (
                'ReadOperationCount', 'WriteOperationCount', 'OtherOperationCount',
                'ReadTransferCount', 'WriteTransferCount', 'OtherTransferCount',
            )]

        class _BasicLimit(ctypes.Structure):
            _fields_ = [
                ('PerProcessUserTimeLimit', ctypes.c_int64),
                ('PerJobUserTimeLimit', ctypes.c_int64),
                ('LimitFlags', wt.DWORD),
                ('MinimumWorkingSetSize', ctypes.c_size_t),
                ('MaximumWorkingSetSize', ctypes.c_size_t),
                ('ActiveProcessLimit', wt.DWORD),
                ('Affinity', ctypes.c_size_t),
                ('PriorityClass', wt.DWORD),
                ('SchedulingClass', wt.DWORD),
            ]

        class _ExtendedLimit(ctypes.Structure):
            _fields_ = [
                ('BasicLimitInformation', _BasicLimit),
                ('IoInfo', _IoCounters),
                ('ProcessMemoryLimit', ctypes.c_size_t),
                ('JobMemoryLimit', ctypes.c_size_t),
                ('PeakProcessMemoryUsed', ctypes.c_size_t),
                ('PeakJobMemoryUsed', ctypes.c_size_t),
            ]

        k32 = ctypes.WinDLL('kernel32', use_last_error=True)
        k32.CreateJobObjectW.argtypes = [wt.LPVOID, wt.LPCWSTR]
        k32.CreateJobObjectW.restype = wt.HANDLE
        k32.SetInformationJobObject.argtypes = [wt.HANDLE, wt.INT, wt.LPVOID, wt.DWORD]
        k32.SetInformationJobObject.restype = wt.BOOL
        k32.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
        k32.AssignProcessToJobObject.restype = wt.BOOL
        k32.CloseHandle.argtypes = [wt.HANDLE]
        k32.CloseHandle.restype = wt.BOOL

        job = k32.CreateJobObjectW(None, None)
        if not job:
            return None
        info = _ExtendedLimit()
        info.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if not k32.SetInformationJobObject(job, 9, ctypes.byref(info), ctypes.sizeof(info)):
            k32.CloseHandle(job)
            return None
        if not k32.AssignProcessToJobObject(job, handle):
            k32.CloseHandle(job)
            return None
        _PROCESS_JOBS[proc] = job
        return job
    except Exception:
        return None


def _close_windows_job(proc, terminate=False):
    job = _PROCESS_JOBS.pop(proc, None)
    if not job:
        return False
    try:
        import ctypes
        import ctypes.wintypes as wt

        k32 = ctypes.WinDLL('kernel32', use_last_error=True)
        k32.TerminateJobObject.argtypes = [wt.HANDLE, wt.UINT]
        k32.TerminateJobObject.restype = wt.BOOL
        k32.CloseHandle.argtypes = [wt.HANDLE]
        k32.CloseHandle.restype = wt.BOOL
        if terminate:
            k32.TerminateJobObject(job, 1)
        k32.CloseHandle(job)
        return True
    except Exception:
        return False


@contextmanager
def _cancellation_signals():
    """Convert SIGINT/SIGTERM/SIGBREAK into Python exceptions so finally blocks clean up."""
    prev_handlers = {}
    signals = [signal.SIGINT, signal.SIGTERM]
    if hasattr(signal, 'SIGBREAK'):
        signals.append(signal.SIGBREAK)

    def _on_signal(signum, _frame):
        if signum == signal.SIGINT:
            raise KeyboardInterrupt
        raise SystemExit(128 + signum)

    for sig in signals:
        try:
            prev_handlers[sig] = signal.getsignal(sig)
            signal.signal(sig, _on_signal)
        except (ValueError, OSError):
            pass
    try:
        yield prev_handlers
    finally:
        for sig, prev in prev_handlers.items():
            try:
                signal.signal(sig, prev)
            except (ValueError, OSError):
                pass


def process_options(cwd):
    options = dict(cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                   stderr=subprocess.STDOUT, shell=False)
    if os.name == 'nt':
        startup = subprocess.STARTUPINFO()
        startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        startup.wShowWindow = 0
        options.update(startupinfo=startup, creationflags=subprocess.CREATE_NO_WINDOW)
    elif not _IN_REPLAY_WORKER:
        options['start_new_session'] = True
    return options


def _terminate_process_tree(proc):
    """Stop a subprocess and its entire process tree so no child holds workspace files open."""
    prev_signals = {}
    sigs = [signal.SIGINT, signal.SIGTERM]
    if hasattr(signal, 'SIGBREAK'):
        sigs.append(signal.SIGBREAK)
    for sig in sigs:
        try:
            prev_signals[sig] = signal.getsignal(sig)
            signal.signal(sig, signal.SIG_IGN)
        except (ValueError, OSError):
            pass
    try:
        if os.name == 'nt':
            # Always terminate the Job Object even when the leader already exited, so any
            # surviving descendant still holding stdout or workspace files is killed too.
            _close_windows_job(proc, terminate=True)
            if proc.poll() is None:
                try:
                    subprocess.run(
                        ['taskkill', '/PID', str(proc.pid), '/T', '/F'],
                        **process_options(ROOT),
                        timeout=10,
                    )
                except (OSError, subprocess.TimeoutExpired):
                    pass
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    try:
                        proc.kill()
                        proc.wait(timeout=3)
                    except (OSError, subprocess.TimeoutExpired):
                        pass
        else:
            # Signal the child's own POSIX process group when it leads one; otherwise (e.g.
            # inside replay_worker where start_new_session is omitted so children share the
            # parent hive-guard group), terminate and kill the child directly.
            owns_pgroup = False
            try:
                owns_pgroup = (os.getpgid(proc.pid) == proc.pid)
            except (ProcessLookupError, OSError):
                try:
                    os.killpg(proc.pid, 0)
                    owns_pgroup = True
                except (ProcessLookupError, OSError):
                    owns_pgroup = False

            if owns_pgroup:
                try:
                    os.killpg(proc.pid, signal.SIGTERM)
                except (ProcessLookupError, OSError):
                    pass
                deadline = time.monotonic() + 3.0
                alive = True
                while time.monotonic() < deadline:
                    proc.poll()
                    try:
                        os.killpg(proc.pid, 0)
                    except (ProcessLookupError, OSError):
                        alive = False
                        break
                    time.sleep(0.05)
                if alive:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except (ProcessLookupError, OSError):
                        pass
            elif proc.poll() is None:
                try:
                    proc.terminate()
                except OSError:
                    pass
                deadline = time.monotonic() + 3.0
                while time.monotonic() < deadline and proc.poll() is None:
                    time.sleep(0.05)
                if proc.poll() is None:
                    try:
                        proc.kill()
                    except OSError:
                        pass
            try:
                proc.wait(timeout=3)
            except (OSError, subprocess.TimeoutExpired):
                pass
    finally:
        for sig, prev in prev_signals.items():
            try:
                signal.signal(sig, prev)
            except (ValueError, OSError):
                pass


def _terminate_active_children():
    for proc in list(_ACTIVE_CHILDREN):
        _terminate_process_tree(proc)
        if proc.poll() is not None:
            _ACTIVE_CHILDREN.discard(proc)


def _run_supervised(args, cwd=ROOT, timeout=None):
    """Run a child with interruptible draining, Windows Job Object / POSIX group kill, and optional timeout."""
    proc = subprocess.Popen(args, **process_options(cwd))
    _attach_windows_job(proc)
    _ACTIVE_CHILDREN.add(proc)
    chunks = []

    def _drain():
        if proc.stdout is None:
            return
        try:
            while True:
                data = proc.stdout.read(65536)
                if not data:
                    break
                chunks.append(data)
        except OSError:
            pass

    reader = threading.Thread(target=_drain, daemon=True)
    reader.start()
    deadline = (time.monotonic() + timeout) if timeout is not None else None
    try:
        # Poll with a short timeout so Windows console interrupts wake the main thread promptly
        # instead of blocking inside an uninterruptible anonymous-pipe read or busy-spinning on EOF.
        while True:
            wait_step = 0.1
            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    _terminate_process_tree(proc)
                    reader.join(timeout=5.0)
                    raise subprocess.TimeoutExpired(args, timeout, output=b''.join(chunks))
                wait_step = min(wait_step, remaining)
            try:
                proc.wait(timeout=wait_step)
                break
            except subprocess.TimeoutExpired:
                pass
        reader.join(timeout=5.0)
        if reader.is_alive():
            _terminate_process_tree(proc)
            reader.join(timeout=5.0)
            raise RuntimeError(f'{args[0]} output stream did not close; no attestation written.')
    except BaseException:
        _terminate_process_tree(proc)
        raise
    finally:
        if proc.stdout is not None and not reader.is_alive():
            try:
                proc.stdout.close()
            except OSError:
                pass
        if proc.poll() is not None and not reader.is_alive():
            _close_windows_job(proc, terminate=False)
            _ACTIVE_CHILDREN.discard(proc)
    return proc.returncode, b''.join(chunks)


def run(args, cwd=ROOT):
    returncode, output = _run_supervised(args, cwd=cwd)
    if returncode:
        raise RuntimeError(f'{args[0]} failed ({returncode}); no attestation written.\n'
                           + output.decode('utf-8', errors='replace'))
    return output


def _handle_remove_readonly(func, path, exc_info):
    try:
        if not os.path.islink(path):
            mode = stat.S_IRWXU if os.path.isdir(path) else (stat.S_IWRITE | stat.S_IREAD)
            os.chmod(path, mode)
        if os.name != 'nt':
            parent = os.path.dirname(path)
            if parent and os.path.isdir(parent):
                os.chmod(parent, os.stat(parent).st_mode | stat.S_IWUSR | stat.S_IXUSR)
        if func is not os.open:
            func(path)
    except (OSError, TypeError):
        pass


def robust_rmtree(path, retries=3):
    """Remove a gate temp directory cleanly on Windows/POSIX (handles read-only .git packfiles)."""
    target = Path(path)
    if not target.exists():
        return True
    rmtree_kwargs = ({'onexc': _handle_remove_readonly}
                     if sys.version_info >= (3, 12)
                     else {'onerror': _handle_remove_readonly})
    for attempt in range(retries + 1):
        try:
            shutil.rmtree(target, **rmtree_kwargs)
            if not target.exists():
                return True
        except OSError:
            pass
        if attempt < retries:
            time.sleep(0.25)
    return not target.exists()


def gate_temp_parent():
    """Return configured absolute parent dir for local-gate-* workspaces, or None for system temp."""
    explicit = os.environ.get('LOCAL_GATE_TEMP_DIR', '').strip()
    if explicit:
        parent = Path(explicit).resolve()
        parent.mkdir(parents=True, exist_ok=True)
        return parent
    scratch = os.environ.get('AGENT_SCRATCH_DIR', '').strip()
    if scratch:
        parent = (Path(scratch) / 'local-gate').resolve()
        parent.mkdir(parents=True, exist_ok=True)
        return parent
    if os.name == 'nt':
        for candidate in (Path(r'D:\agent-scratch'), Path(r'D:\scratch')):
            if candidate.is_dir():
                parent = (candidate / 'local-gate').resolve()
                parent.mkdir(parents=True, exist_ok=True)
                return parent
    return None


def act_cache_args():
    """Return act cache path flags (absolute paths) when scratch/cache env vars are configured."""
    args = []
    scratch = os.environ.get('AGENT_SCRATCH_DIR', '').strip()
    action_cache = os.environ.get('ACT_ACTION_CACHE_DIR', '').strip()
    if not action_cache and scratch:
        action_cache = str(Path(scratch) / 'act-cache' / 'actions')
    if action_cache:
        resolved = Path(action_cache).resolve()
        resolved.mkdir(parents=True, exist_ok=True)
        args.extend(['--action-cache-path', str(resolved)])

    cache_server = os.environ.get('ACT_CACHE_SERVER_DIR', '').strip()
    if not cache_server and scratch:
        cache_server = str(Path(scratch) / 'act-cache' / 'cache')
    if cache_server:
        resolved = Path(cache_server).resolve()
        resolved.mkdir(parents=True, exist_ok=True)
        args.extend(['--cache-server-path', str(resolved)])
    return args


def disk_free_bytes(path):
    return shutil.disk_usage(path).free


def _float_env(name, default):
    raw = os.environ.get(name, '').strip()
    if not raw:
        return float(default)
    try:
        value = float(raw)
    except ValueError:
        raise SystemExit(f'{name} must be a non-negative number of GB, got {raw!r}')
    if not math.isfinite(value) or value < 0:
        raise SystemExit(f'{name} must be a non-negative finite number of GB, got {raw!r}')
    return value


def _janitor_command():
    override = os.environ.get('LOCAL_GATE_JANITOR_SCRIPT', '').strip()
    if override:
        script = Path(override).resolve()
    elif os.name == 'nt':
        script = (Path.home() / 'scripts' / 'agent-janitor.py').resolve()
    else:
        return None
    if not script.is_file():
        return None
    if script.suffix.lower() == '.py':
        return script, [sys.executable, str(script), '--apply', '--fast', '--quiet']
    if script.suffix.lower() == '.ps1' and os.name == 'nt':
        return script, ['powershell.exe', '-NoProfile', '-ExecutionPolicy', 'Bypass',
                        '-WindowStyle', 'Hidden', '-File', str(script), '-Apply', '-Fast', '-Quiet']
    return None


def run_janitor():
    entry = _janitor_command()
    if not entry:
        return False
    script, cmd = entry
    print(f'Low disk space detected; running janitor: {script}', flush=True)
    try:
        with _cancellation_signals():
            returncode, output = _run_supervised(cmd, cwd=ROOT, timeout=600)
    except (OSError, subprocess.SubprocessError, RuntimeError) as exc:
        print(f'Warning: janitor failed ({exc}); continuing to disk check.', file=sys.stderr, flush=True)
        return False
    if output:
        print(output.decode('utf-8', errors='replace').strip(), flush=True)
    return returncode == 0


def ensure_disk_space(temp_parent=None):
    """Guard against starting a gate on a nearly full disk.

    If C: (or root on POSIX) has under 20 GB free, run the janitor first.
    If free space is still under 10 GB (on C: or the effective temp volume), fail fast.
    """
    warn_gb = _float_env('LOCAL_GATE_MIN_FREE_GB', DEFAULT_MIN_FREE_GB)
    hard_gb = _float_env('LOCAL_GATE_HARD_MIN_FREE_GB', DEFAULT_HARD_MIN_FREE_GB)
    sys_drive = (os.environ.get('SystemDrive', 'C:') + '\\') if os.name == 'nt' else '/'

    sys_free_gb = disk_free_bytes(sys_drive) / (1024 ** 3)
    if sys_free_gb < warn_gb:
        run_janitor()
        sys_free_gb = disk_free_bytes(sys_drive) / (1024 ** 3)

    if sys_free_gb < hard_gb:
        raise SystemExit(
            f'Refusing to start local gate: {sys_drive} has only {sys_free_gb:.1f} GB free '
            f'(minimum {hard_gb:.0f} GB required after janitor). Free disk space and retry.'
        )

    effective_temp = Path(temp_parent) if temp_parent is not None else Path(tempfile.gettempdir())
    temp_free_gb = disk_free_bytes(effective_temp) / (1024 ** 3)
    if temp_free_gb < hard_gb:
        raise SystemExit(
            f'Refusing to start local gate: {effective_temp} has only {temp_free_gb:.1f} GB free '
            f'(minimum {hard_gb:.0f} GB required). Free disk space and retry.'
        )


@contextmanager
def scoped_env(overrides):
    previous = {k: os.environ.get(k) for k in overrides}
    try:
        for k, v in overrides.items():
            os.environ[k] = v
        yield
    finally:
        for k, old in previous.items():
            if old is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = old


def _to_act_container_path(path_str):
    """Match nektos/act LinuxContainerEnvironmentExtensions.ToContainerPath()."""
    match = re.match(r'^([a-zA-Z]):\\(.+)$', path_str)
    if match:
        drive = match.group(1).lower()
        rest = match.group(2).replace('\\', '/')
        return f'/mnt/{drive}/{rest}'
    return path_str.replace('\\', '/')


def _act_container_workdirs(snapshot):
    """Candidate container WorkingDir paths act assigns to job, service, and step containers."""
    snap = Path(snapshot)
    candidates = set()
    for raw in (os.path.abspath(str(snap)), str(snap.resolve())):
        converted = _to_act_container_path(raw).rstrip('/')
        if converted:
            candidates.add(converted.lower() if os.name == 'nt' else converted)
    return candidates


def _matches_workdir(path_value, workdirs):
    if not path_value:
        return False
    norm = path_value.rstrip('/')
    if os.name == 'nt':
        norm = norm.lower()
    return any(norm == candidate or norm.startswith(candidate + '/') for candidate in workdirs)


def _cleanup_run_containers(snapshot):
    """Force-remove Docker containers, named act volumes, and networks belonging to this replay."""
    if not snapshot or not shutil.which('docker'):
        return
    workdirs = _act_container_workdirs(snapshot)
    if not workdirs:
        return
    docker_opts = dict(process_options(ROOT), stderr=subprocess.DEVNULL)
    try:
        listing = subprocess.run(
            ['docker', 'ps', '-aq'],
            **docker_opts,
            timeout=15,
        )
        if listing.returncode != 0:
            return
        ids = [
            cid.strip()
            for cid in (listing.stdout or b'').decode('utf-8', errors='replace').splitlines()
            if cid.strip() and not any(ch.isspace() for ch in cid.strip())
        ]
        if not ids:
            return
        inspected = subprocess.run(
            [
                'docker', 'inspect', '--format',
                '{{.Id}}\t{{.Name}}\t{{.Config.WorkingDir}}\t{{.HostConfig.NetworkMode}}\t{{json .Mounts}}',
                *ids,
            ],
            **docker_opts,
            timeout=20,
        )
        # docker inspect exits non-zero if any unrelated container disappeared between ps and inspect,
        # while still writing valid rows for all surviving containers to stdout.
        stdout_text = (inspected.stdout or b'').decode('utf-8', errors='replace')
        if not stdout_text.strip():
            return
        records = []
        for line in stdout_text.splitlines():
            parts = line.split('\t', 4)
            if len(parts) != 5:
                continue
            cid, name, wd, net_mode, mounts_raw = parts
            try:
                mounts = json.loads(mounts_raw) or []
            except json.JSONDecodeError:
                mounts = []
            records.append((cid.strip(), name.strip().lstrip('/'), wd.strip(), net_mode.strip(), mounts))

        owned_ids = set()
        owned_volumes = []
        owned_networks = []
        owned_job_cnames = []

        def _record_container(cid, cname, net_mode, mounts):
            owned_ids.add(cid)
            if net_mode.startswith('act-') and net_mode.endswith('-network') and net_mode not in owned_networks:
                owned_networks.append(net_mode)
            for m in mounts:
                if not isinstance(m, dict) or m.get('Type') != 'volume':
                    continue
                vname = m.get('Name', '')
                if vname in (cname, f'{cname}-env') and vname not in owned_volumes:
                    owned_volumes.append(vname)

        # Pass 1: match act-* containers directly tied to this replay's unique snapshot workdir/mounts.
        for cid, cname, wd, net_mode, mounts in records:
            if not cname.startswith('act-'):
                continue
            mount_hit = any(_matches_workdir(m.get('Destination', ''), workdirs) for m in mounts if isinstance(m, dict))
            if _matches_workdir(wd, workdirs) or mount_hit:
                _record_container(cid, cname, net_mode, mounts)
                if cname not in owned_job_cnames:
                    owned_job_cnames.append(cname)

        # Pass 2: include act service containers (whose --workdir may be overridden by the service image,
        # e.g. '/', and whose job container may use 'host' networking while services use act-*-network)
        # that carry nektos/act's job-name prefix on an act-*-network, plus act step containers mounting
        # this job's named workspace volume (e.g. at /github/workspace).
        if owned_job_cnames or owned_volumes:
            svc_prefixes = tuple(jc[:63].rstrip('-') + '-' for jc in owned_job_cnames)
            for cid, cname, _wd, net_mode, mounts in records:
                if cid in owned_ids or not cname.startswith('act-'):
                    continue
                on_act_net = net_mode.startswith('act-') and net_mode.endswith('-network')
                same_job_service = bool(on_act_net and svc_prefixes and cname.startswith(svc_prefixes))
                mounts_job_vol = any(
                    isinstance(m, dict) and m.get('Type') == 'volume' and m.get('Name', '') in owned_volumes
                    for m in mounts
                )
                if same_job_service or mounts_job_vol:
                    _record_container(cid, cname, net_mode, mounts)

        owned_containers = [cid for cid, *_ in records if cid in owned_ids]

        if owned_containers:
            subprocess.run(
                ['docker', 'rm', '-f', '-v', *owned_containers],
                **process_options(ROOT),
                timeout=30,
            )
        if owned_volumes:
            subprocess.run(
                ['docker', 'volume', 'rm', '-f', *owned_volumes],
                **process_options(ROOT),
                timeout=20,
            )
        if owned_networks:
            subprocess.run(
                ['docker', 'network', 'rm', *owned_networks],
                **process_options(ROOT),
                timeout=20,
            )
    except (OSError, subprocess.SubprocessError):
        pass


@contextmanager
def managed_gate_dir(parent=None):
    """Create a local-gate-* temp dir and delete it (plus act tarballs & run containers) on exit, error, or cancel."""
    temp = Path(tempfile.mkdtemp(prefix='local-gate-', dir=str(parent) if parent else None))
    cleaned = False

    def cleanup(remove_containers=False):
        nonlocal cleaned
        if cleaned:
            return True
        _terminate_active_children()
        if remove_containers:
            _cleanup_run_containers(temp / 'checkout')
        if robust_rmtree(temp):
            cleaned = True
            return True
        print(f'Warning: failed to remove local-gate workspace: {temp}', file=sys.stderr, flush=True)
        return False

    atexit.register(cleanup, True)
    prev_handlers = {}
    signals = [signal.SIGINT, signal.SIGTERM]
    if hasattr(signal, 'SIGBREAK'):
        signals.append(signal.SIGBREAK)

    def _on_signal(signum, _frame):
        # Unwind cleanly through finally blocks instead of running rmtree inside the signal handler.
        if signum == signal.SIGINT:
            raise KeyboardInterrupt
        raise SystemExit(128 + signum)

    for sig in signals:
        try:
            prev_handlers[sig] = signal.getsignal(sig)
            signal.signal(sig, _on_signal)
        except (ValueError, OSError):
            pass

    failed = False
    try:
        yield temp
    except BaseException:
        failed = True
        raise
    finally:
        # Ignore repeat signals while cleanup runs so a second Ctrl+C cannot abandon rmtree.
        for sig in prev_handlers:
            try:
                signal.signal(sig, signal.SIG_IGN)
            except (ValueError, OSError):
                pass
        removed = False
        try:
            removed = cleanup(remove_containers=failed)
        finally:
            for sig, prev in prev_handlers.items():
                try:
                    signal.signal(sig, prev)
                except (ValueError, OSError):
                    pass
        if removed:
            atexit.unregister(cleanup)


def free_port():
    """Ask the OS for a port unused on every interface (act binds the outbound IP): gates running side by side must not share act's 34567."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(('', 0))
        return sock.getsockname()[1]


def bind_failed(error, port):
    """True only when act itself reports it cannot bind the artifact port we chose.

    act logs the port on every normal startup ("Start server on http://addr:port"), so the port
    alone proves nothing. Its listener failure is a fatal log line:
    time="..." level=fatal msg="listen tcp addr:port: bind: Only one usage of each socket address ..."
    A fatal log makes act exit, so that line is the last thing it prints: only the final non-empty
    line is examined. Job output, including a multi-line step name that quotes the message, is
    never last.
    """
    markers = '|'.join(re.escape(marker) for marker in BIND_ERRORS)
    fatal = re.compile(rf'^time="[^"]*" level=fatal msg="listen tcp \S*:{port}: bind: [^"]*?(?:{markers})',
                       re.IGNORECASE)
    lines = [line for line in str(error).splitlines() if line.strip()]
    return bool(lines) and fatal.match(lines[-1]) is not None


def snapshot_checkout(temp, sha, base_sha, base_ref, repository):
    """Copy committed objects/files, never ignored files or source Git config."""
    snapshot = temp / 'checkout'
    run(['git', '-c', 'core.hooksPath=', '-c', 'init.templateDir=', 'clone',
         '--no-local', '--no-checkout', str(ROOT), str(snapshot)])
    prefix = ['git', '-C', str(snapshot)]
    run(prefix + ['config', 'core.hooksPath', '.git/no-hooks'])
    run(prefix + ['config', 'core.autocrlf', 'false'])
    run(prefix + ['remote', 'set-url', 'origin', f'https://github.com/{repository}.git'])
    # Base may have advanced since the operator last fetched. Fetch only into
    # the sanitized clone; no workstation auth configuration is copied to it.
    try:
        run(prefix + ['cat-file', '-e', base_sha + '^{commit}'])
    except RuntimeError:
        run(prefix + ['fetch', 'origin', base_sha])
    run(prefix + ['update-ref', 'refs/remotes/origin/' + base_ref, base_sha])
    run(prefix + ['checkout', '--detach', sha])
    if any(path.is_symlink() for path in snapshot.rglob('*')):
        raise RuntimeError('Local replay refuses symlinks that could escape its snapshot.')
    return snapshot


def replay_jobs(jobs, temp, logs, snapshot=None):
    snapshot = snapshot if snapshot is not None else (temp / 'checkout')
    event = temp / 'event.json'
    empty = temp / 'empty'
    act_tmp = temp / 'act-tmp'
    act_tmp.mkdir(parents=True, exist_ok=True)
    cache_args = act_cache_args()
    results = []
    for job in jobs:
        workflow = snapshot / job['workflow']
        command = ['act', 'pull_request', '-W', str(workflow), '-j', job['job'],
                   '--eventpath', str(event), '--secret-file', str(empty),
                   '--env-file', str(empty), '--var-file', str(empty),
                   '--secret', 'GITHUB_TOKEN=', '--env', 'GITHUB_TOKEN=',
                   '--rm', '--container-daemon-socket', '-',
                   '--artifact-server-path', str(temp / 'artifacts'),
                   '--container-architecture', 'linux/amd64',
                   '-P', 'ubuntu-latest=ghcr.io/catthehacker/ubuntu:act-latest',
                   '-P', 'ubuntu-24.04=ghcr.io/catthehacker/ubuntu:act-24.04',
                   *cache_args]
        print(f'Replaying {job["workflow"]}: {job["job"]}', flush=True)
        # Route act's workspace tarballs (os.TempDir()) into act-tmp so they stay off C:
        # and are always deleted with this run's temp directory.
        tmp_str = str(act_tmp)
        with scoped_env({'TEMP': tmp_str, 'TMP': tmp_str, 'TMPDIR': tmp_str}):
            # Own artifact-server port per replay; retry once if another process wins the bind race.
            port, retry = free_port(), None
            try:
                output = run(command + ['--artifact-server-port', str(port)], cwd=snapshot)
            except RuntimeError as error:
                if not bind_failed(error, port):
                    raise
                # Keep the failed attempt's output too: evidence must show a retry happened.
                first = str(error).encode('utf-8')
                first_sha = hashlib.sha256(first).hexdigest()
                first_log = logs / (Path(job['workflow']).name + '-' + job['job'] + '.attempt1-' + first_sha[:12] + '.log')
                first_log.write_bytes(first)
                retry = {'failed_attempt_port': port, 'failed_attempt_output_sha256': first_sha,
                         'failed_attempt_log': str(first_log)}
                output = run(command + ['--artifact-server-port', str(free_port())], cwd=snapshot)
        # A zero exit with every job skipped is not evidence of a passing gate.
        if b'Job succeeded' not in output:
            raise RuntimeError('Replay did not report a successful job; no attestation written.')
        log = logs / (Path(job['workflow']).name + '-' + job['job'] + '.log')
        log.write_bytes(output)
        results.append(dict(job, workflow_sha256=hashlib.sha256(workflow.read_bytes()).hexdigest(),
                                     output_sha256=hashlib.sha256(output).hexdigest(), log=str(log),
                                     **(retry or {})))
    return results


def gate_executable():
    guard = shutil.which('hive-guard')
    if not guard:
        return None
    probe = subprocess.run([guard, 'gate', '--help'], **process_options(ROOT))
    if probe.returncode == 2 and not probe.stdout.strip():
        return None  # Versions before the gate subcommand return plain usage status.
    if probe.returncode or b'hive-guard gate run <heavy|medium|free>' not in probe.stdout:
        raise RuntimeError('Could not verify hive-guard gate support; no attestation written.')
    return str(Path(guard).resolve())


def replay_with_gate(jobs, temp, logs, sha, snapshot=None):
    guard = gate_executable()
    if guard is None:
        print('hive-guard gate unavailable; no heavy gate taken.', flush=True)
        return replay_jobs(jobs, temp, logs, snapshot=snapshot)
    print('Running the replay through the hive-guard heavy gate.', flush=True)
    command = [guard, 'gate', 'run', 'heavy', '--', sys.executable, str(Path(__file__).resolve()),
               '--replay-jobs', str(temp), sha]
    process = subprocess.Popen(command, **process_options(ROOT))
    _attach_windows_job(process)
    _ACTIVE_CHILDREN.add(process)

    def _pump():
        if process.stdout is None:
            return
        try:
            while chunk := process.stdout.read1(65536):
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
        except OSError:
            pass

    reader = threading.Thread(target=_pump, daemon=True)
    reader.start()
    try:
        while True:
            try:
                rc = process.wait(timeout=0.1)
                break
            except subprocess.TimeoutExpired:
                pass
        reader.join(timeout=5.0)
        if reader.is_alive():
            _terminate_process_tree(process)
            reader.join(timeout=5.0)
            raise RuntimeError('Heavy gate output stream did not close; no attestation written.')
        if rc:
            raise RuntimeError(f'Heavy gate replay failed ({process.returncode}); no attestation written.')
    except BaseException:
        _terminate_process_tree(process)
        raise
    finally:
        if process.stdout is not None and not reader.is_alive():
            try:
                process.stdout.close()
            except OSError:
                pass
        if process.poll() is not None and not reader.is_alive():
            _close_windows_job(process, terminate=False)
            _ACTIVE_CHILDREN.discard(process)
    return json.loads((temp / 'replay-jobs.json').read_text(encoding='utf-8'))


def replay_worker(temp, sha):
    # The private worker replays the checked-out job list. Attestation remains with the parent.
    global _IN_REPLAY_WORKER
    if os.environ.get('HIVE_GATE_HELD') != '1':
        raise SystemExit('The replay worker requires a held gate.')
    if not re.fullmatch(r'[0-9a-f]{40}', sha):
        raise SystemExit('Invalid replay HEAD.')
    # Keep child processes (including act) in the parent hive-guard POSIX process group
    # so a single parent killpg terminates the whole replay tree together on cancel.
    _IN_REPLAY_WORKER = True
    try:
        with _cancellation_signals():
            if run(['git', 'rev-parse', 'HEAD']).decode().strip() != sha:
                raise SystemExit('The checkout changed before replay; no attestation written.')
            snapshot = temp / 'checkout'
            if run(['git', '-C', str(snapshot), 'rev-parse', 'HEAD']).decode().strip() != sha:
                raise SystemExit('The replay snapshot does not match HEAD.')
            jobs = json.loads((snapshot / 'scripts/local-gate.json').read_text(encoding='utf-8'))['jobs']
            gitdir = Path(run(['git', 'rev-parse', '--absolute-git-dir']).decode().strip())
            results = replay_jobs(jobs, temp, gitdir / 'local-gate-logs' / sha)
            (temp / 'replay-jobs.json').write_text(json.dumps(results), encoding='utf-8')
    except BaseException:
        _terminate_active_children()
        raise
    finally:
        _IN_REPLAY_WORKER = False


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if len(argv) == 3 and argv[0] == '--replay-jobs':
        return replay_worker(Path(argv[1]), argv[2])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pr', type=int)
    parser.add_argument('--attest', action='store_true', help='Post evidence to this PR after success')
    parser.add_argument('--list', action='store_true', help='Inspect coverage without running tests')
    args = parser.parse_args(argv)
    config = json.loads((ROOT / 'scripts/local-gate.json').read_text(encoding='utf-8'))
    if args.list:
        print(json.dumps(config, indent=2))
        return
    if args.pr is None:
        parser.error('--pr is required unless --list is used')
    if not shutil.which('act'):
        raise SystemExit('Install nektos/act and start a Docker Engine first; see CONTRIBUTING-CI.md.')
    if run(['git', 'status', '--porcelain']).strip():
        raise SystemExit('Commit or remove working-tree changes before running the gate.')
    sha = run(['git', 'rev-parse', 'HEAD']).decode().strip()
    pr = json.loads(run(['gh', 'api', f'repos/{config["repository"]}/pulls/{args.pr}']))
    if pr['head']['sha'] != sha or pr['head']['repo']['full_name'] != config['repository']:
        raise SystemExit('The PR head must match the clean local HEAD in this repository.')
    if not config['jobs']:
        raise SystemExit('No credential-free local jobs configured; use the hosted gate.')
    temp_parent = gate_temp_parent()
    ensure_disk_space(temp_parent)
    evidence = {'sha': sha, 'base_sha': pr['base']['sha'], 'command':
                f'python scripts/check.py --pr {args.pr}', 'jobs': [], 'hosted_only': config['hosted_only']}
    gitdir = Path(run(['git', 'rev-parse', '--absolute-git-dir']).decode().strip())
    logs = gitdir / 'local-gate-logs' / sha
    logs.mkdir(parents=True, exist_ok=True)
    evidence['act_version'] = run(['act', '--version']).decode().strip()
    # Refuse hidden act configuration: it can inject mounts, credentials, or skipped jobs.
    for path in [ROOT / '.actrc', Path.home() / '.actrc',
                 Path(os.environ.get('XDG_CONFIG_HOME', str(Path.home() / '.config'))) / 'act/actrc',
                 Path.home() / 'Library/Application Support/act/actrc',
                 Path(os.environ.get('LOCALAPPDATA', str(Path.home() / 'AppData/Local'))) / 'act/actrc',
                 Path(os.environ.get('APPDATA', str(Path.home() / 'AppData/Roaming'))) / 'act/actrc']:
        if path.exists():
            raise SystemExit(f'Review/remove act configuration before replay: {path}')
    with managed_gate_dir(temp_parent) as temp:
        event = temp / 'event.json'
        local_pr = dict(pr, draft=False)
        event.write_text(json.dumps({'action': 'ready_for_review', 'number': args.pr,
                                     'pull_request': local_pr, 'repository': pr['base']['repo']}), encoding='utf-8')
        empty = temp / 'empty'
        empty.write_text('', encoding='utf-8')
        snapshot = snapshot_checkout(temp, sha, pr['base']['sha'], pr['base']['ref'], config['repository'])
        evidence['jobs'] = replay_with_gate(config['jobs'], temp, logs, sha, snapshot=snapshot)
        if run(['git', 'rev-parse', 'HEAD']).decode().strip() != sha or run(['git', 'status', '--porcelain']).strip():
            raise SystemExit('The checkout changed during replay; no attestation written.')
        latest = json.loads(run(['gh', 'api', f'repos/{config["repository"]}/pulls/{args.pr}']))
        if latest['head']['sha'] != sha or latest['base']['sha'] != pr['base']['sha']:
            raise SystemExit('PR head/base changed during replay; rerun the gate.')
        report = gitdir / 'local-gate-evidence.json'
        report.write_text(json.dumps(evidence, indent=2) + '\n', encoding='utf-8')
        digest = hashlib.sha256(report.read_bytes()).hexdigest()
        print(f'PASS {sha}; evidence SHA256 {digest}; {report}')
        if args.attest:
            body = temp / 'comment.md'
            body.write_text('Local gate evidence (hosted checks remain mandatory)\n\n```json\n'
                            + report.read_text(encoding='utf-8') + '\n```\nEvidence SHA256: `' + digest
                            + '`\nContainer replay verifies the workflow commands, not hosted OS/platform parity.\n', encoding='utf-8')
            run(['gh', 'pr', 'comment', str(args.pr), '--repo', config['repository'], '--body-file', str(body)])


if __name__ == '__main__':
    main()
