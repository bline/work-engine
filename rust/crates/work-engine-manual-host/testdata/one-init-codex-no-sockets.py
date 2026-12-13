# Linux test fixture only. Not the production receiver's confinement boundary.
import ctypes as c
import errno
import fcntl
import os
import resource
import stat
import sys

for fd in (0, 1):
    assert stat.S_ISFIFO(os.fstat(fd).st_mode)
assert stat.S_ISCHR(os.fstat(2).st_mode) or stat.S_ISFIFO(os.fstat(2).st_mode)
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
libc = c.CDLL(None, use_errno=True)
if libc.prctl(38, 1, 0, 0, 0) != 0:  # PR_SET_NO_NEW_PRIVS
    raise OSError(c.get_errno(), 'no_new_privs')
s = c.CDLL('libseccomp.so.2')
s.seccomp_init.argtypes = [c.c_uint32]
s.seccomp_init.restype = c.c_void_p
s.seccomp_syscall_resolve_name.argtypes = [c.c_char_p]
s.seccomp_rule_add.argtypes = [c.c_void_p, c.c_uint32, c.c_int, c.c_uint]
s.seccomp_load.argtypes = [c.c_void_p]
ctx = s.seccomp_init(0x7fff0000)
assert ctx
for name in ('socket socketpair connect bind listen accept accept4 io_uring_setup '
             'io_uring_enter io_uring_register pidfd_getfd process_vm_readv '
             'process_vm_writev ptrace').split():
    num = s.seccomp_syscall_resolve_name(name.encode())
    assert num >= 0, name
    assert s.seccomp_rule_add(ctx, 0x00050000 | errno.EPERM, num, 0) == 0, name
assert s.seccomp_load(ctx) == 0
args = sys.argv[1:]
first_unowned = 3
if args[0] == '--keep-fd3':
    stdin, relay = os.fstat(0), os.fstat(3)
    assert stat.S_ISFIFO(relay.st_mode)
    assert (relay.st_dev, relay.st_ino) != (stdin.st_dev, stdin.st_ino)
    assert fcntl.fcntl(3, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY
    first_unowned = 4
    args = args[1:]
os.closerange(first_unowned, resource.getrlimit(resource.RLIMIT_NOFILE)[0])
os.execve(args[0], args, {'PATH': '/usr/bin:/bin', 'HOME': '/nonexistent'})
