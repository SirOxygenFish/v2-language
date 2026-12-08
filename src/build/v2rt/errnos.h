/* glibc's strerror texts by errno name, which V2 (Rust's io::Error) prints: a program
 * Cosmopolitan builds (--ape) has other texts for some ("Arg list too long"). Made once
 * from glibc 2.44 with strerrorname_np; a name the C library lacks is left out. Comparisons,
 * not a table: Cosmopolitan's errno names are values read at run time. */
#ifdef EPERM
    if (e == EPERM) return "Operation not permitted";
#endif
#ifdef ENOENT
    if (e == ENOENT) return "No such file or directory";
#endif
#ifdef ESRCH
    if (e == ESRCH) return "No such process";
#endif
#ifdef EINTR
    if (e == EINTR) return "Interrupted system call";
#endif
#ifdef EIO
    if (e == EIO) return "Input/output error";
#endif
#ifdef ENXIO
    if (e == ENXIO) return "No such device or address";
#endif
#ifdef E2BIG
    if (e == E2BIG) return "Argument list too long";
#endif
#ifdef ENOEXEC
    if (e == ENOEXEC) return "Exec format error";
#endif
#ifdef EBADF
    if (e == EBADF) return "Bad file descriptor";
#endif
#ifdef ECHILD
    if (e == ECHILD) return "No child processes";
#endif
#ifdef EAGAIN
    if (e == EAGAIN) return "Resource temporarily unavailable";
#endif
#ifdef ENOMEM
    if (e == ENOMEM) return "Cannot allocate memory";
#endif
#ifdef EACCES
    if (e == EACCES) return "Permission denied";
#endif
#ifdef EFAULT
    if (e == EFAULT) return "Bad address";
#endif
#ifdef ENOTBLK
    if (e == ENOTBLK) return "Block device required";
#endif
#ifdef EBUSY
    if (e == EBUSY) return "Device or resource busy";
#endif
#ifdef EEXIST
    if (e == EEXIST) return "File exists";
#endif
#ifdef EXDEV
    if (e == EXDEV) return "Invalid cross-device link";
#endif
#ifdef ENODEV
    if (e == ENODEV) return "No such device";
#endif
#ifdef ENOTDIR
    if (e == ENOTDIR) return "Not a directory";
#endif
#ifdef EISDIR
    if (e == EISDIR) return "Is a directory";
#endif
#ifdef EINVAL
    if (e == EINVAL) return "Invalid argument";
#endif
#ifdef ENFILE
    if (e == ENFILE) return "Too many open files in system";
#endif
#ifdef EMFILE
    if (e == EMFILE) return "Too many open files";
#endif
#ifdef ENOTTY
    if (e == ENOTTY) return "Inappropriate ioctl for device";
#endif
#ifdef ETXTBSY
    if (e == ETXTBSY) return "Text file busy";
#endif
#ifdef EFBIG
    if (e == EFBIG) return "File too large";
#endif
#ifdef ENOSPC
    if (e == ENOSPC) return "No space left on device";
#endif
#ifdef ESPIPE
    if (e == ESPIPE) return "Illegal seek";
#endif
#ifdef EROFS
    if (e == EROFS) return "Read-only file system";
#endif
#ifdef EMLINK
    if (e == EMLINK) return "Too many links";
#endif
#ifdef EPIPE
    if (e == EPIPE) return "Broken pipe";
#endif
#ifdef EDOM
    if (e == EDOM) return "Numerical argument out of domain";
#endif
#ifdef ERANGE
    if (e == ERANGE) return "Numerical result out of range";
#endif
#ifdef EDEADLK
    if (e == EDEADLK) return "Resource deadlock avoided";
#endif
#ifdef ENAMETOOLONG
    if (e == ENAMETOOLONG) return "File name too long";
#endif
#ifdef ENOLCK
    if (e == ENOLCK) return "No locks available";
#endif
#ifdef ENOSYS
    if (e == ENOSYS) return "Function not implemented";
#endif
#ifdef ENOTEMPTY
    if (e == ENOTEMPTY) return "Directory not empty";
#endif
#ifdef ELOOP
    if (e == ELOOP) return "Too many levels of symbolic links";
#endif
#ifdef ENOMSG
    if (e == ENOMSG) return "No message of desired type";
#endif
#ifdef EIDRM
    if (e == EIDRM) return "Identifier removed";
#endif
#ifdef ECHRNG
    if (e == ECHRNG) return "Channel number out of range";
#endif
#ifdef EL2NSYNC
    if (e == EL2NSYNC) return "Level 2 not synchronized";
#endif
#ifdef EL3HLT
    if (e == EL3HLT) return "Level 3 halted";
#endif
#ifdef EL3RST
    if (e == EL3RST) return "Level 3 reset";
#endif
#ifdef ELNRNG
    if (e == ELNRNG) return "Link number out of range";
#endif
#ifdef EUNATCH
    if (e == EUNATCH) return "Protocol driver not attached";
#endif
#ifdef ENOCSI
    if (e == ENOCSI) return "No CSI structure available";
#endif
#ifdef EL2HLT
    if (e == EL2HLT) return "Level 2 halted";
#endif
#ifdef EBADE
    if (e == EBADE) return "Invalid exchange";
#endif
#ifdef EBADR
    if (e == EBADR) return "Invalid request descriptor";
#endif
#ifdef EXFULL
    if (e == EXFULL) return "Exchange full";
#endif
#ifdef ENOANO
    if (e == ENOANO) return "No anode";
#endif
#ifdef EBADRQC
    if (e == EBADRQC) return "Invalid request code";
#endif
#ifdef EBADSLT
    if (e == EBADSLT) return "Invalid slot";
#endif
#ifdef EBFONT
    if (e == EBFONT) return "Bad font file format";
#endif
#ifdef ENOSTR
    if (e == ENOSTR) return "Device not a stream";
#endif
#ifdef ENODATA
    if (e == ENODATA) return "No data available";
#endif
#ifdef ETIME
    if (e == ETIME) return "Timer expired";
#endif
#ifdef ENOSR
    if (e == ENOSR) return "Out of streams resources";
#endif
#ifdef ENONET
    if (e == ENONET) return "Machine is not on the network";
#endif
#ifdef ENOPKG
    if (e == ENOPKG) return "Package not installed";
#endif
#ifdef EREMOTE
    if (e == EREMOTE) return "Object is remote";
#endif
#ifdef ENOLINK
    if (e == ENOLINK) return "Link has been severed";
#endif
#ifdef EADV
    if (e == EADV) return "Advertise error";
#endif
#ifdef ESRMNT
    if (e == ESRMNT) return "Srmount error";
#endif
#ifdef ECOMM
    if (e == ECOMM) return "Communication error on send";
#endif
#ifdef EPROTO
    if (e == EPROTO) return "Protocol error";
#endif
#ifdef EMULTIHOP
    if (e == EMULTIHOP) return "Multihop attempted";
#endif
#ifdef EDOTDOT
    if (e == EDOTDOT) return "RFS specific error";
#endif
#ifdef EBADMSG
    if (e == EBADMSG) return "Bad message";
#endif
#ifdef EOVERFLOW
    if (e == EOVERFLOW) return "Value too large for defined data type";
#endif
#ifdef ENOTUNIQ
    if (e == ENOTUNIQ) return "Name not unique on network";
#endif
#ifdef EBADFD
    if (e == EBADFD) return "File descriptor in bad state";
#endif
#ifdef EREMCHG
    if (e == EREMCHG) return "Remote address changed";
#endif
#ifdef ELIBACC
    if (e == ELIBACC) return "Can not access a needed shared library";
#endif
#ifdef ELIBBAD
    if (e == ELIBBAD) return "Accessing a corrupted shared library";
#endif
#ifdef ELIBSCN
    if (e == ELIBSCN) return ".lib section in a.out corrupted";
#endif
#ifdef ELIBMAX
    if (e == ELIBMAX) return "Attempting to link in too many shared libraries";
#endif
#ifdef ELIBEXEC
    if (e == ELIBEXEC) return "Cannot exec a shared library directly";
#endif
#ifdef EILSEQ
    if (e == EILSEQ) return "Invalid or incomplete multibyte or wide character";
#endif
#ifdef ERESTART
    if (e == ERESTART) return "Interrupted system call should be restarted";
#endif
#ifdef ESTRPIPE
    if (e == ESTRPIPE) return "Streams pipe error";
#endif
#ifdef EUSERS
    if (e == EUSERS) return "Too many users";
#endif
#ifdef ENOTSOCK
    if (e == ENOTSOCK) return "Socket operation on non-socket";
#endif
#ifdef EDESTADDRREQ
    if (e == EDESTADDRREQ) return "Destination address required";
#endif
#ifdef EMSGSIZE
    if (e == EMSGSIZE) return "Message too long";
#endif
#ifdef EPROTOTYPE
    if (e == EPROTOTYPE) return "Protocol wrong type for socket";
#endif
#ifdef ENOPROTOOPT
    if (e == ENOPROTOOPT) return "Protocol not available";
#endif
#ifdef EPROTONOSUPPORT
    if (e == EPROTONOSUPPORT) return "Protocol not supported";
#endif
#ifdef ESOCKTNOSUPPORT
    if (e == ESOCKTNOSUPPORT) return "Socket type not supported";
#endif
#ifdef EOPNOTSUPP
    if (e == EOPNOTSUPP) return "Operation not supported";
#endif
#ifdef EPFNOSUPPORT
    if (e == EPFNOSUPPORT) return "Protocol family not supported";
#endif
#ifdef EAFNOSUPPORT
    if (e == EAFNOSUPPORT) return "Address family not supported by protocol";
#endif
#ifdef EADDRINUSE
    if (e == EADDRINUSE) return "Address already in use";
#endif
#ifdef EADDRNOTAVAIL
    if (e == EADDRNOTAVAIL) return "Cannot assign requested address";
#endif
#ifdef ENETDOWN
    if (e == ENETDOWN) return "Network is down";
#endif
#ifdef ENETUNREACH
    if (e == ENETUNREACH) return "Network is unreachable";
#endif
#ifdef ENETRESET
    if (e == ENETRESET) return "Network dropped connection on reset";
#endif
#ifdef ECONNABORTED
    if (e == ECONNABORTED) return "Software caused connection abort";
#endif
#ifdef ECONNRESET
    if (e == ECONNRESET) return "Connection reset by peer";
#endif
#ifdef ENOBUFS
    if (e == ENOBUFS) return "No buffer space available";
#endif
#ifdef EISCONN
    if (e == EISCONN) return "Transport endpoint is already connected";
#endif
#ifdef ENOTCONN
    if (e == ENOTCONN) return "Transport endpoint is not connected";
#endif
#ifdef ESHUTDOWN
    if (e == ESHUTDOWN) return "Cannot send after transport endpoint shutdown";
#endif
#ifdef ETOOMANYREFS
    if (e == ETOOMANYREFS) return "Too many references: cannot splice";
#endif
#ifdef ETIMEDOUT
    if (e == ETIMEDOUT) return "Connection timed out";
#endif
#ifdef ECONNREFUSED
    if (e == ECONNREFUSED) return "Connection refused";
#endif
#ifdef EHOSTDOWN
    if (e == EHOSTDOWN) return "Host is down";
#endif
#ifdef EHOSTUNREACH
    if (e == EHOSTUNREACH) return "No route to host";
#endif
#ifdef EALREADY
    if (e == EALREADY) return "Operation already in progress";
#endif
#ifdef EINPROGRESS
    if (e == EINPROGRESS) return "Operation now in progress";
#endif
#ifdef ESTALE
    if (e == ESTALE) return "Stale file handle";
#endif
#ifdef EUCLEAN
    if (e == EUCLEAN) return "Structure needs cleaning";
#endif
#ifdef ENOTNAM
    if (e == ENOTNAM) return "Not a XENIX named type file";
#endif
#ifdef ENAVAIL
    if (e == ENAVAIL) return "No XENIX semaphores available";
#endif
#ifdef EISNAM
    if (e == EISNAM) return "Is a named type file";
#endif
#ifdef EREMOTEIO
    if (e == EREMOTEIO) return "Remote I/O error";
#endif
#ifdef EDQUOT
    if (e == EDQUOT) return "Disk quota exceeded";
#endif
#ifdef ENOMEDIUM
    if (e == ENOMEDIUM) return "No medium found";
#endif
#ifdef EMEDIUMTYPE
    if (e == EMEDIUMTYPE) return "Wrong medium type";
#endif
#ifdef ECANCELED
    if (e == ECANCELED) return "Operation canceled";
#endif
#ifdef ENOKEY
    if (e == ENOKEY) return "Required key not available";
#endif
#ifdef EKEYEXPIRED
    if (e == EKEYEXPIRED) return "Key has expired";
#endif
#ifdef EKEYREVOKED
    if (e == EKEYREVOKED) return "Key has been revoked";
#endif
#ifdef EKEYREJECTED
    if (e == EKEYREJECTED) return "Key was rejected by service";
#endif
#ifdef EOWNERDEAD
    if (e == EOWNERDEAD) return "Owner died";
#endif
#ifdef ENOTRECOVERABLE
    if (e == ENOTRECOVERABLE) return "State not recoverable";
#endif
#ifdef ERFKILL
    if (e == ERFKILL) return "Operation not possible due to RF-kill";
#endif
#ifdef EHWPOISON
    if (e == EHWPOISON) return "Memory page has hardware error";
#endif
