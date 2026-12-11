"""Collect a GPU Trace on a remote Linux target (e.g. a Jetson AGX Thor) with the Nsight Graphics CLI over SSH, copy
the trace here and import it into Hodr Profiler.

The Windows Nsight Graphics install has no Linux target, so the app cannot launch a remote app itself. This script runs
the target's own `ngfx` (Nsight Graphics for Linux arm64 / L4T) with the settings the app's Collect dialog sends to
`gpu_trace.launch_session`, then imports the trace: through the running app's MCP endpoint (`import_trace`, the trace
then shows in the UI and gets its analysis), or with `--store` into a store file (no app needed).

  python remote_collect.py --host user@thor --exe /home/user/app/bin/vkbench --dir /home/user/app \
      --args "--input in.raw16 --repeat-seconds 20" --trigger submit --trigger-value 300 --limit-submits 10

Run it from PowerShell or cmd: Git Bash rewrites /home/... and /tmp/... arguments into Windows paths (or set
MSYS_NO_PATHCONV=1).

Target setup (Jetson AGX Thor, L4T R39 / JetPack 7):
- Nsight Graphics for Linux arm64: the nvidia_nsight_graphics_<version>-linux_arm64.deb from
  developer.nvidia.com/nsight-graphics (`sudo apt install ./<deb>`; the Jetson apt repo has Nsight Systems and Compute
  only). It contains the L4T target (host/linux-v4l_l4t-...) and supports "Thor GB10B" GPU Trace.
- SSH key login; passwordless `sudo` when the driver restricts the GPU counters to admins (RmProfilingAdminOnly: 1 in
  /proc/driver/nvidia/params, the L4T default), as ngfx then must run as root.
- vulkaninfo (or nvidia-smi) to detect the architecture, else pass --architecture.
"""
import argparse
import json
import os
import posixpath
import re
import shlex
import subprocess
import sys
import time
import urllib.request

APP_DATA = os.path.join(os.environ.get('APPDATA', os.path.expanduser('~')), 'com.hodr.profiler')
ENDPOINT = os.path.join(APP_DATA, 'mcp-endpoint.json')
REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..'))

# Same values as model::CollectPreset (pm_bandwidth_mb, pc_samples_per_pm_interval_per_sm).
PRESETS = {'timing': (4000, None), 'metrics': (16000, None), 'shader_profiling': (16000, 100)}
# GPU name (Vulkan deviceName / nvidia-smi) -> ngfx architecture (ingest::collect::KNOWN_ARCHITECTURES). ngfx applies
# arch-specific options (bandwidth, shader profiler) only to the --architecture it names: a --per-arch-config-path
# entry sets the metric set and the shader profiler but not pm-bandwidth-limit (measured on Thor, Nsight 2026.4.1).
ARCH_BY_NAME = [(r'Thor', 'Thor GB10B'), (r'Orin', 'Orin GA10B'), (r'RTX (PRO )?50\d\d|RTX PRO \d+ Blackwell|GB20', 'Blackwell GB20x'),
                (r'RTX 40\d\d|Ada|L4\b|L40', 'Ada'), (r'RTX 30\d\d|RTX A\d+|A10\b|A40|GA10', 'Ampere GA10x'),
                (r'RTX 20\d\d|GTX 16\d\d|Quadro RTX|T4\b|TU1', 'Turing')]
NSIGHT_MAX_PM_BUFFER_MB = 4295
HES_BUFFER_KB = 10000
# Where the Linux arm64 (L4T) and x64 .deb packages install ngfx.
NGFX_GLOB = '/opt/nvidia/nsight-graphics-for-linux*/nsight-graphics-for-linux*/host/linux-*/ngfx'


def ssh(host, command, check=True, capture=True):
    cmd = ['ssh', '-o', 'BatchMode=yes', host, command]
    r = subprocess.run(cmd, capture_output=capture, text=True, encoding='utf-8', errors='replace')
    if check and r.returncode != 0:
        sys.exit(f'ssh {host}: {command}\n{r.stdout}{r.stderr}')
    return r


def find_ngfx(host):
    """The newest ngfx on the target (version sort of the install folders)."""
    r = ssh(host, f'ls -d {NGFX_GLOB} 2>/dev/null | sort -V | tail -1', check=False)
    path = r.stdout.strip()
    if not path:
        sys.exit(f'{host}: no Nsight Graphics for Linux found ({NGFX_GLOB}); install the linux_arm64 .deb '
                 'from developer.nvidia.com/nsight-graphics, or pass --ngfx')
    return path


def needs_root(host):
    """The open kernel module restricts the GPU performance counters to root unless RmProfilingAdminOnly is 0
    (NVreg_RestrictProfilingToAdminUsers=0); Jetson Linux ships it at 1."""
    r = ssh(host, "grep -s '^RmProfilingAdminOnly' /proc/driver/nvidia/params", check=False)
    return r.stdout.split(':')[-1].strip() != '0' if r.stdout.strip() else False


def detect_architecture(host):
    r = ssh(host, "vulkaninfo --summary 2>/dev/null | sed -n 's/^[[:space:]]*deviceName[[:space:]]*= //p'; "
                  "nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null", check=False)
    for name in r.stdout.splitlines():
        for pattern, arch in ARCH_BY_NAME:
            if re.search(pattern, name):
                return arch, name.strip()
    sys.exit(f'{host}: cannot tell the GPU architecture from "{r.stdout.strip()}"; pass --architecture')


def ngfx_command(a, ngfx, sudo):
    bandwidth, pc_samples = PRESETS[a.preset]
    # ingest::collect::pm_duration_ms: the duration sizes the PM buffer at Nsight's cap; the limit stops the trace.
    duration_ms = min(max(-(-NSIGHT_MAX_PM_BUFFER_MB * 1000 // bandwidth), 30), 10000)
    start = {'frame': '--start-after-frames', 'submit': '--start-after-submits', 'timer': '--start-after-ms'}[a.trigger]
    if a.limit_submits is not None and (a.trigger == 'submit' or a.limit_frames is None):
        limit = ['--limit-to-submits', str(a.limit_submits)]
    else:
        limit = ['--limit-to-frames', str(a.limit_frames if a.limit_frames is not None else 3)]
    args = [ngfx, '--activity', 'GPU Trace Profiler', '--exe', a.exe, '--dir', a.dir or posixpath.dirname(a.exe),
            '--output-dir', a.remote_dir, start, str(a.trigger_value), *limit, '--max-duration-ms', str(duration_ms),
            '--architecture', a.architecture, '--metric-set-id', '0', '--real-time-shader-profiler',
            '--pm-bandwidth-limit', str(bandwidth), '--allocated-hes-buffer-memory-kb', str(HES_BUFFER_KB),
            '--set-gpu-clocks', a.gpu_clocks]
    if pc_samples:
        # Shader profiling preset, as the app's collect sends it: the most PC samples and the per-line SASS counters
        # (executed instructions, active threads per line).
        args += ['--pc-samples-per-pm-interval-per-sm', str(pc_samples), '--per-line-active-threads-per-warp', 'true']
    if a.args:
        args += ['--args', a.args]
    # --platform is not passed: Qt takes it as its own -platform option. QT_QPA_PLATFORM=offscreen lets the CLI start
    # without a display (it initialises Qt even for a command-line capture).
    run = 'env QT_QPA_PLATFORM=offscreen ' + ' '.join(shlex.quote(x) for x in args)
    if sudo:
        run = 'sudo -n ' + run
    if a.lock:
        # flock as the login user: a root process cannot open another user's file in sticky /tmp (protected_regular).
        run = f'flock {shlex.quote(a.lock)} {run}'
    return f'mkdir -p {shlex.quote(a.remote_dir)} && {run}'


class App:
    """The running app's MCP endpoint (streamable HTTP, bearer token)."""

    def __init__(self):
        e = json.load(open(ENDPOINT))
        self.url, self.token, self.session, self.id = e['url'], e['token'], None, 0
        self.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                                    'clientInfo': {'name': 'remote-collect', 'version': '1'}})
        self.post({'jsonrpc': '2.0', 'method': 'notifications/initialized'})

    def post(self, body):
        headers = {'Content-Type': 'application/json', 'Accept': 'application/json, text/event-stream',
                   'Authorization': 'Bearer ' + self.token}
        if self.session:
            headers['Mcp-Session-Id'] = self.session
        with urllib.request.urlopen(urllib.request.Request(self.url, json.dumps(body).encode(), headers), timeout=600) as r:
            self.session = r.headers.get('Mcp-Session-Id', self.session)
            text = r.read().decode()
        if not text.strip():
            return None
        if text.lstrip().startswith('{'):
            return json.loads(text)
        messages = [json.loads(line[5:]) for line in text.splitlines() if line.startswith('data:') and line[5:].strip()]
        return messages[-1] if messages else None

    def request(self, method, params):
        self.id += 1
        reply = self.post({'jsonrpc': '2.0', 'id': self.id, 'method': method, 'params': params})
        if 'error' in reply:
            raise RuntimeError(reply['error'])
        return reply['result']

    def call(self, tool, args):
        result = self.request('tools/call', {'name': tool, 'arguments': args})
        text = '\n'.join(c.get('text', '') for c in result.get('content', []) if c.get('type') == 'text')
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return {'text': text}


def app_running():
    try:
        pid = json.load(open(ENDPOINT))['pid']
    except (OSError, ValueError, KeyError):
        return False
    r = subprocess.run(['tasklist', '/FI', f'PID eq {pid}', '/NH'], capture_output=True, text=True)
    return str(pid) in r.stdout


def import_into_app(path):
    app = App()
    job = app.call('import_trace', {'path': path, 'wait_s': 300}).get('job') or {}
    while job.get('state') in ('queued', 'running'):
        job = app.call('job_status', {'job_id': job['job_id'], 'wait_s': 300}).get('job', job)
    if job.get('state') != 'done':
        sys.exit(f'import failed: {job.get("error") or job}')
    print(f'imported as trace {job.get("trace_id")} (the app queues its analysis)')


def import_into_store(path, store):
    cmd = ['cargo', 'run', '-q', '-p', 'profile-mcp', '--release', '--example', 'import_store', '--', path, store]
    if subprocess.run(cmd, cwd=REPO).returncode != 0:
        sys.exit('import_store failed')


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--host', required=True, help='SSH destination (key auth), e.g. user@10.0.0.2')
    p.add_argument('--exe', required=True, help='absolute path of the program on the target')
    p.add_argument('--dir', help="working directory on the target (default: the program's folder)")
    p.add_argument('--args', default='', help='program arguments, one string')
    p.add_argument('--trigger', choices=['frame', 'submit', 'timer'], default='frame',
                   help='start after N presents, N queue submits (compute-only apps) or N ms')
    p.add_argument('--trigger-value', type=int, default=100)
    p.add_argument('--limit-frames', type=int)
    p.add_argument('--limit-submits', type=int)
    p.add_argument('--preset', choices=sorted(PRESETS), default='metrics')
    p.add_argument('--gpu-clocks', choices=['unaltered', 'base', 'boost'], default='unaltered',
                   help='Nsight clock lock during the trace (default unaltered: keep the target\'s own clock setup, '
                        'e.g. jetson_clocks)')
    p.add_argument('--lock', help='run the capture under `flock LOCK` on the target (shared-GPU etiquette)')
    p.add_argument('--sudo', choices=['auto', 'yes', 'no'], default='auto',
                   help='run ngfx as root (auto: when the driver restricts the counters to admin users)')
    p.add_argument('--architecture', help='ngfx architecture name, e.g. "Thor GB10B" (default: from the GPU name)')
    p.add_argument('--ngfx', help='ngfx path on the target (default: the newest Nsight Graphics for Linux found)')
    p.add_argument('--remote-dir', default='hodr-traces', help='trace folder on the target (relative to its $HOME)')
    p.add_argument('--out', default=os.path.join(APP_DATA, 'traces'), help='local folder for the trace')
    p.add_argument('--store', help='import into this store file with the import_store example instead of the app')
    p.add_argument('--no-import', action='store_true')
    a = p.parse_args()
    if a.trigger == 'submit' and a.limit_submits is None and a.limit_frames is None:
        a.limit_submits = 1

    if not a.remote_dir.startswith('/'):
        a.remote_dir = ssh(a.host, 'echo $HOME').stdout.strip() + '/' + a.remote_dir
    ngfx = a.ngfx or find_ngfx(a.host)
    gpu = ''
    if not a.architecture:
        a.architecture, gpu = detect_architecture(a.host)
    sudo = a.sudo == 'yes' or (a.sudo == 'auto' and needs_root(a.host))
    command = ngfx_command(a, ngfx, sudo)
    print(f'{a.host}: {gpu or a.architecture} ({a.architecture}), {ngfx}' + (' (as root: the driver restricts the GPU counters to admin users)' if sudo else ''))
    t = time.time()
    r = ssh(a.host, command, check=False)
    log = r.stdout + r.stderr
    for line in log.splitlines():
        if re.search(r'WARNING|ERROR|INFO: (Sample duration|The following metrics)|Error', line):
            print('  ' + line)
    m = re.search(r'GPU Trace report saved to (\S+\.ngfx-gputrace)', log)
    if r.returncode != 0 or not m:
        sys.exit(f'capture failed (exit {r.returncode}):\n{log[-4000:]}')
    remote = m.group(1)
    print(f'captured {remote} in {time.time() - t:.0f} s')

    os.makedirs(a.out, exist_ok=True)
    local = os.path.join(a.out, os.path.basename(remote))
    if subprocess.run(['scp', '-q', '-o', 'BatchMode=yes', f'{a.host}:{remote}', local]).returncode != 0:
        sys.exit('scp failed')
    print(f'copied to {local}')
    if a.no_import:
        return
    if a.store:
        import_into_store(local, a.store)
    elif app_running():
        import_into_app(local)
    else:
        print('Hodr Profiler is not running: open the trace there (Import), or rerun with --store <profiles.duckdb>')


if __name__ == '__main__':
    main()
