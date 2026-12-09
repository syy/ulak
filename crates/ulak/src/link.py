"""Ulak's link helper: runs the commands that channels of the shared ssh connection bring."""
import binascii
import errno
import fcntl
import json
import os
import platform
import pwd
import queue
import select
import signal
import socket
import stat
import struct
import subprocess
import sys
import threading
import time
import traceback

VERSION = 1
HEADER = struct.Struct(">BI")
# An O frame carries a whole command line, sometimes with a helper's source in it.
MAX_FRAME = 1 << 24
CHUNK = 1 << 16
GRACE = 5
DRAIN = 1
TAIL = 1 << 20
CHANNELS = 256
# Each command holds four descriptors: its channel and three pipes.
PER_CHANNEL = 4
LOG_KEPT = 1 << 16
# Popen cannot make the pty the controlling terminal, so the child does it before exec.
CTTY = ("import fcntl,os,sys,termios;fcntl.ioctl(0,termios.TIOCSCTTY,0);"
        "os.execv(sys.argv[1],sys.argv[1:])")


def frame(kind, payload=b""):
    return HEADER.pack(ord(kind), len(payload)) + payload


def exactly(conn, size):
    data = bytearray()
    while len(data) < size:
        chunk = conn.recv(size - len(data))
        if not chunk:
            return None
        data += chunk
    return bytes(data)


class Peer:
    def __init__(self, conn):
        self.conn = conn
        self.lock = threading.Lock()
        self.gone = threading.Event()

    def send(self, kind, payload=b""):
        if self.gone.is_set():
            return False
        try:
            with self.lock:
                self.conn.sendall(frame(kind, payload))
            return True
        except OSError:
            self.gone.set()
            return False

    def recv(self):
        try:
            head = exactly(self.conn, HEADER.size)
            if head is None:
                return None
            kind, size = HEADER.unpack(head)
            if size > MAX_FRAME:
                return None
            payload = exactly(self.conn, size) if size else b""
            if payload is None:
                return None
            return chr(kind), payload
        except OSError:
            return None


def signal_named(name):
    if not (name.isalpha() and name.isupper()):
        return None
    value = getattr(signal, "SIG" + name, None)
    return None if value is None else int(value)


def signal_name(number):
    try:
        return signal.Signals(number).name[3:]
    except ValueError:
        return str(number)


def winsize(fd, size):
    rows = int(size.get("rows") or 24)
    cols = int(size.get("cols") or 80)
    import termios
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


class Command:
    def __init__(self, peer, request):
        self.peer = peer
        self.pty = request.get("pty")
        self.inbox = queue.Queue(maxsize=16)
        self.pumps = []
        self.done = threading.Event()
        self.closing = threading.Event()
        self.cut = threading.Event()
        self.stdin_ended = False
        env = dict(os.environ)
        if self.pty and self.pty.get("term"):
            env["TERM"] = str(self.pty["term"])
        line = request["sh"]
        if self.pty:
            master, slave = os.openpty()
            try:
                winsize(master, self.pty)
                self.child = subprocess.Popen(
                    [sys.executable, "-c", CTTY, "/bin/sh", "-c", line],
                    stdin=slave, stdout=slave, stderr=slave,
                    start_new_session=True, env=env)
            except BaseException:
                os.close(master)
                raise
            finally:
                os.close(slave)
            self.master = master
            self.stdin = master
            self.outputs = [(master, "1")]
        else:
            self.master = None
            self.child = subprocess.Popen(
                ["/bin/sh", "-c", line],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, start_new_session=True, env=env)
            self.stdin = self.child.stdin.fileno()
            self.outputs = [(self.child.stdout.fileno(), "1"),
                            (self.child.stderr.fileno(), "2")]
        self.feeder = threading.Thread(target=self.feed, daemon=True)

    def start(self):
        for fd, kind in self.outputs:
            pump = threading.Thread(target=self.pump, args=(fd, kind), daemon=True)
            pump.start()
            self.pumps.append(pump)
        self.feeder.start()
        threading.Thread(target=self.finish, daemon=True).start()

    def pump(self, fd, kind):
        # A client that left still has its output drained, so a full pipe never stops the command.
        poller = select.poll() if self.master is not None else None
        if poller is not None:
            poller.register(fd, select.POLLIN)
        while True:
            if poller is not None:
                while not self.cut.is_set() and not poller.poll(200):
                    pass
            if self.cut.is_set():
                self.rest(fd, kind, poller)
                return
            try:
                data = os.read(fd, CHUNK)
            except OSError as e:
                if e.errno == errno.EINTR:
                    continue
                break  # EIO: a pty whose last slave closed
            if not data:
                break
            self.peer.send(kind, data)

    def rest(self, fd, kind, poller):
        left = TAIL
        while left > 0 and poller.poll(0):
            try:
                data = os.read(fd, min(CHUNK, left))
            except OSError:
                return
            if not data:
                return
            left -= len(data)
            self.peer.send(kind, data)

    def feed(self):
        while not self.closing.is_set():
            try:
                data = self.inbox.get(timeout=0.5)
            except queue.Empty:
                continue
            if data is None:
                if self.master is None:
                    try:
                        self.child.stdin.close()
                    except OSError:
                        pass
                return
            try:
                view = memoryview(data)
                while view and not self.closing.is_set():
                    view = view[os.write(self.stdin, view):]
            except OSError:
                pass

    def finish(self):
        code = self.child.wait()
        if self.master is not None:
            for pump in self.pumps:
                pump.join(DRAIN)
            self.cut.set()
        for pump in self.pumps:
            pump.join()
        # Set before X is sent: a client that read X may close at once and must not be
        # taken for one that left.
        self.done.set()
        if code < 0:
            exit = {"signal": signal_name(-code), "number": -code}
            self.peer.send("X", json.dumps(exit).encode())
        else:
            self.peer.send("X", json.dumps({"code": code}).encode())
        try:
            self.peer.conn.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        # Descriptors close only once no thread can use them: a closed number is reused
        # by the next channel.
        self.closing.set()
        self.feeder.join(GRACE)
        if self.feeder.is_alive() or any(pump.is_alive() for pump in self.pumps):
            return
        if self.master is not None:
            os.close(self.master)
        else:
            for pipe in (self.child.stdin, self.child.stdout, self.child.stderr):
                try:
                    pipe.close()
                except OSError:
                    pass

    def deliver(self, data):
        if self.stdin_ended:
            return True
        if data is None:
            self.stdin_ended = True
        while True:
            try:
                self.inbox.put(data, timeout=0.5)
                return True
            except queue.Full:
                if self.left():
                    return False
                if self.child.poll() is not None:
                    self.stdin_ended = True
                    return True

    def left(self):
        hup = getattr(select, "POLLRDHUP", 0)
        if not hup:
            return False
        poller = select.poll()
        poller.register(self.peer.conn.fileno(), hup)
        return bool(poller.poll(0))

    def signal(self, name):
        number = signal_named(name)
        if number is None:
            return
        try:
            os.killpg(self.child.pid, number)
        except OSError:
            pass

    def resize(self, payload):
        if self.master is None:
            return
        try:
            winsize(self.master, json.loads(payload.decode()))
        except (OSError, ValueError, TypeError, AttributeError):
            pass

    def hangup(self):
        if self.child.poll() is not None and not self.group_alive():
            return
        try:
            os.killpg(self.child.pid, signal.SIGHUP)
        except OSError:
            return
        deadline = time.monotonic() + GRACE
        while time.monotonic() < deadline:
            if self.child.poll() is not None and not self.group_alive():
                return
            time.sleep(0.1)
        try:
            os.killpg(self.child.pid, signal.SIGKILL)
        except OSError:
            pass

    def group_alive(self):
        try:
            os.killpg(self.child.pid, 0)
            return True
        except OSError:
            return False


def channel(conn, server):
    peer = Peer(conn)
    command = None
    try:
        hello = {"v": VERSION, "pid": os.getpid(), "python": platform.python_version()}
        # "full" is said before the request, so the client can still take the command to ssh.
        full = server.busy() > server.channels
        if full:
            hello["full"] = True
        if not peer.send("H", json.dumps(hello).encode()) or full:
            return
        # A signal or a resize can arrive before the request it is meant for.
        pending = []
        while True:
            got = peer.recv()
            if got is None:
                return
            if got[0] == "O":
                break
            if got[0] not in "KW":
                return
            pending.append(got)
        try:
            request = json.loads(got[1].decode())
            if not isinstance(request.get("sh"), str):
                raise ValueError("the request names no command")
            command = Command(peer, request)
        except (OSError, ValueError, TypeError, AttributeError, UnicodeDecodeError) as e:
            peer.send("F", str(e).encode())
            return
        server.running(command, True)
        try:
            command.start()
        except RuntimeError:
            command.hangup()
            peer.send("F", b"the helper could not start a thread for the command")
            return
        for kind, payload in pending:
            if kind == "K":
                command.signal(payload.decode("ascii", "replace"))
            else:
                command.resize(payload)
        while True:
            got = peer.recv()
            if got is None:
                break
            kind, payload = got
            if kind == "0":
                if not command.deliver(payload if payload else None):
                    break
            elif kind == "K":
                command.signal(payload.decode("ascii", "replace"))
            elif kind == "W":
                command.resize(payload)
        # Closed after X is a client that is done; before it, one that left.
        if not command.done.is_set():
            command.hangup()
        command.closing.set()
    finally:
        try:
            conn.close()
        except OSError:
            pass
        if command is not None:
            server.running(command, False)
        server.left()


class Server:
    def __init__(self, path, life):
        self.path = path
        self.retire_at = time.monotonic() + life
        self.wake = min(5.0, max(life, 0.2))
        self.lock = threading.Lock()
        self.active = 0
        self.commands = set()
        self.channels = channels()
        self.ready = None
        self.login = login_groups()
        self.groups_at = time.monotonic()
        self.went_stale = False

    def busy(self):
        with self.lock:
            return self.active

    def joined(self):
        with self.lock:
            self.active += 1

    def left(self):
        with self.lock:
            self.active -= 1

    def running(self, command, yes):
        with self.lock:
            if yes:
                self.commands.add(command)
            else:
                self.commands.discard(command)

    def serve(self):
        old = signal.signal(signal.SIGTERM, stopped)
        try:
            self.listen()
        except BaseException:
            self.abandon()
            raise
        finally:
            signal.signal(signal.SIGTERM, old)

    def listen(self):
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        old = os.umask(0o177)
        try:
            listener.bind(self.path)
        finally:
            os.umask(old)
        listener.listen(128)
        inode = os.stat(self.path).st_ino
        if self.ready is not None:
            os.write(self.ready, b"ok")
            os.close(self.ready)
            self.ready = None
        listener.settimeout(self.wake)
        accepting = True
        while True:
            if accepting:
                try:
                    conn, _ = listener.accept()
                except socket.timeout:
                    conn = None
                except OSError:
                    # Out of descriptors or memory for now: the client waits in the backlog.
                    time.sleep(0.1)
                    conn = None
                if conn is not None and self.stale():
                    # A login now would get other groups: closed unanswered, so the client starts
                    # the next helper with them.
                    conn.close()
                    conn = None
                if conn is not None:
                    conn.settimeout(None)
                    self.joined()
                    try:
                        threading.Thread(target=channel, args=(conn, self), daemon=True).start()
                    except RuntimeError:
                        self.left()
                        conn.close()
                    if time.monotonic() < self.retire_at and not self.stale():
                        continue
            else:
                time.sleep(self.wake)
            if accepting and (time.monotonic() >= self.retire_at or self.stale()
                              or not self.ours(inode)):
                # Unlink the name before closing the listener: until it closes no `start` can see
                # this helper as gone, so the name is still this helper's own.
                if self.ours(inode):
                    try:
                        os.unlink(self.path)
                    except OSError:
                        pass
                listener.close()
                accepting = False
            if not accepting and self.busy() == 0:
                return

    def ours(self, inode):
        try:
            st = os.lstat(self.path)
        except OSError:
            return False
        return stat.S_ISSOCK(st.st_mode) and st.st_ino == inode

    def stale(self):
        if self.went_stale or self.login is None or time.monotonic() - self.groups_at < 1:
            return self.went_stale
        self.groups_at = time.monotonic()
        name, gid, groups = self.login
        try:
            self.went_stale = set(os.getgrouplist(name, gid)) != groups
        except (OSError, KeyError):
            pass
        return self.went_stale

    def abandon(self):
        with self.lock:
            groups = [command.child.pid for command in self.commands]
        for pid in groups:
            try:
                os.killpg(pid, signal.SIGHUP)
            except OSError:
                pass
        deadline = time.monotonic() + GRACE
        while time.monotonic() < deadline and any(group_alive(pid) for pid in groups):
            time.sleep(0.1)
        for pid in groups:
            try:
                os.killpg(pid, signal.SIGKILL)
            except OSError:
                pass


def stopped(number, frame):
    raise SystemExit(128 + number)


def group_alive(pid):
    try:
        os.killpg(pid, 0)
        return True
    except OSError:
        return False


def channels():
    try:
        import resource
        soft = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    except (ImportError, ValueError, OSError):
        return CHANNELS
    if soft == resource.RLIM_INFINITY:
        return CHANNELS
    return max(1, min(CHANNELS, (soft - 64) // PER_CHANNEL))


def login_groups():
    if not sys.platform.startswith("linux") or not hasattr(os, "getgrouplist"):
        return None
    try:
        entry = pwd.getpwuid(os.getuid())
        return entry.pw_name, entry.pw_gid, set(os.getgrouplist(entry.pw_name, entry.pw_gid))
    except (OSError, KeyError):
        return None


def login_lacks_groups():
    login = login_groups()
    if login is None:
        return False
    try:
        have = set(os.getgroups()) | {os.getegid()}
    except OSError:
        return False
    # Only gains count: a login may have more groups than the account lists (pam_group).
    return not login[2] <= have


def answers(path):
    conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    conn.settimeout(3)
    try:
        conn.connect(path)
        got = Peer(conn).recv()
        if got is None or got[0] != "H":
            return False
        return json.loads(got[1].decode()).get("v") == VERSION
    except (OSError, ValueError):
        return False
    finally:
        conn.close()


def private_dir():
    uid = os.getuid()
    candidates = []
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        candidates.append(os.path.join(runtime, "ulak"))
    candidates.append("/tmp/ulak-%d" % uid)
    candidates.append(os.path.join(os.path.expanduser("~"), ".ulak", "run"))
    for path in candidates:
        # sun_path holds 104 bytes on macOS: this, a NAME and ".sock".
        if len(path) > 60:
            continue
        try:
            os.makedirs(path, mode=0o700, exist_ok=True)
            st = os.lstat(path)
            if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid:
                continue
            if stat.S_IMODE(st.st_mode) & 0o077:
                os.chmod(path, 0o700)
            return path
        except OSError:
            continue
    return None


def start(name, life):
    directory = private_dir()
    if directory is None:
        print("ulak-link refused: no private directory for the socket")
        return 1
    connection = os.environ.get("SSH_CONNECTION")
    if connection:
        name += "-%08x" % (binascii.crc32(connection.encode()) & 0xffffffff)
    path = os.path.join(directory, name + ".sock")
    # Before `answers`: a helper of this login lacks the group as well.
    if login_lacks_groups():
        print("ulak-link stale")
        return 0
    lock = os.open(os.path.join(directory, name + ".lock"),
                   os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0), 0o600)
    fcntl.flock(lock, fcntl.LOCK_EX)
    if answers(path):
        print("ulak-link ready " + path)
        return 0
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    sys.stdout.flush()
    readable, writable = os.pipe()
    pid = os.fork()
    if pid == 0:
        server = None
        try:
            os.close(readable)
            os.close(lock)
            os.setsid()
            if os.fork():
                os._exit(0)
            null = os.open(os.devnull, os.O_RDWR)
            log = open_log(os.path.join(directory, name + ".log"), null)
            for fd, to in ((0, null), (1, null), (2, log)):
                os.dup2(to, fd)
            os.chdir(os.path.expanduser("~"))
            server = Server(path, life)
            server.ready = writable
            server.serve()
        except BaseException as e:
            if server is None or server.ready is not None:
                try:
                    os.write(writable, ("failed: %s" % e).encode()[:200])
                except OSError:
                    pass
            elif not isinstance(e, SystemExit):
                traceback.print_exc()
        finally:
            os._exit(0)
    os.close(writable)
    os.waitpid(pid, 0)
    said = os.read(readable, 256)
    if said != b"ok":
        print("ulak-link refused: " + (said.decode("utf-8", "replace") or "the helper did not start"))
        return 1
    print("ulak-link ready " + path)
    return 0


def open_log(path, fallback):
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND
                     | getattr(os, "O_NOFOLLOW", 0), 0o600)
    except OSError:
        return fallback
    try:
        if os.fstat(fd).st_size > LOG_KEPT:
            os.ftruncate(fd, 0)
    except OSError:
        pass
    return fd


def main(argv):
    if len(argv) >= 3 and argv[0] == "start":
        return start(argv[1], float(argv[2]))
    if len(argv) >= 3 and argv[0] == "serve":
        Server(argv[1], float(argv[2])).serve()
        return 0
    print("usage: start NAME LIFE | serve PATH LIFE")
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
