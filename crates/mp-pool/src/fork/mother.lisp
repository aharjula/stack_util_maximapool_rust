;;; SPDX-License-Identifier: GPL-3.0-or-later
;;;
;;; The mother of MaximaPool's SBCL fork spawner: a running copy of an
;;; endpoint's saved image that forks Maxima workers on request. The
;;; server's fork module (mod.rs beside this file) explains why and how.
;;;
;;; The server starts an endpoint's saved image with a SOCK_SEQPACKET socket
;;; as descriptor 3, loads this file and calls RUN. The mother then serves
;;; requests on the socket. Each request is one message: an s-expression
;;;
;;;   (:spawn :ops OPS :env (("NAME" . "VALUE") ...) :cwd "DIR"
;;;           :stdin I :stdout J [:stderr K] [:cgroup C] [:exec ("PROGRAM" "ARG" ...)])
;;;
;;; with descriptors attached (SCM_RIGHTS). Index 0 is the report pipe;
;;; :stdin, :stdout and :stderr name the child's standard streams (without
;;; :stderr, it shares standard output). The mother forks and replies
;;; (:forked PID) or (:error "MESSAGE").
;;;
;;; :cgroup names the worker cgroup's directory. The mother then creates the
;;; child in it with clone3(CLONE_INTO_CGROUP), and the child skips the
;;; plan's step that joins the cgroup: moving a running process into a
;;; cgroup waits for an RCU grace period, tens of milliseconds on a busy
;;; machine, and holds back every fork meanwhile. A raw clone3 bypasses
;;; glibc's fork, which records the child's thread id in its thread
;;; structure; without that, signalling the main thread from another one
;;; (as SBCL's GC does) fails. So the clone asks the kernel to write the id
;;; there (CLONE_CHILD_SETTID), as glibc's fork does. The offset of that
;;; field is glibc's own, so the mother finds it at startup in its main
;;; thread and checks it against the finalizer thread; if that, or anything
;;; else the clone needs, is not there, or clone3 fails once, it forks as
;;; before and the child joins the cgroup itself. The first reply says which
;;; it is; a (:forked PID "NOTE") reports a change.
;;;
;;; The child closes the socket, takes the descriptors as its standard
;;; streams and runs OPS, the sandbox plan that the server computed: one
;;; (STEP-CODE :OPERATION ARGUMENTS...) per system call, in order. If one
;;; fails, the child writes the step code and the errno to the report pipe
;;; and exits. The child must be a single thread while it does so: unshare,
;;; seccomp and no_new_privs act on the calling thread only, and SBCL keeps
;;; a finalizer thread, which SB-POSIX:FORK restarts on both sides. So the
;;; child stops it first, checks that it is alone, and starts it again after
;;; the plan, when a new thread inherits the sandbox. For the same reason
;;; the fork into a new pid namespace is a plain fork(2): a thread cannot be
;;; started across that boundary.
;;;
;;; Otherwise the child closes every other descriptor, rebuilds its Lisp
;;; streams and returns from RUN into the Maxima REPL, exactly like a
;;; freshly started image waiting for input. With :exec it executes that
;;; program instead, which is how the sandbox conformance checks run
;;; through the mother. All policy (what to unshare,
;;; mount, limit or filter) lives in the server; this file only executes it.

(defpackage :maximapool-mother
  (:use :common-lisp)
  (:export #:run))

(in-package :maximapool-mother)

;;; System calls

(defvar *sys-close-range* 436)
(defvar *sys-mount-setattr* 442)

(defmacro libc (name result &rest args)
  "Calls the C function NAME; ARGS are (type value) pairs."
  `(sb-alien:alien-funcall
    (sb-alien:extern-alien ,name (function ,result ,@(mapcar #'first args)))
    ,@(mapcar #'second args)))

(define-condition step-failed (error)
  ((step :initarg :step :reader failed-step)
   (errno :initarg :errno :reader failed-errno))
  (:report (lambda (c s)
             (format s "step ~d failed: ~a" (failed-step c)
                     (sb-int:strerror (failed-errno c))))))

(defvar *step* 0 "The step code of the operation being run.")

(defvar *worker-gc-bytes* nil
  "The image's own BYTES-CONSED-BETWEEN-GCS, which the mother lowers and a
child restores before it becomes a worker.")

(defun check (result)
  "Signals STEP-FAILED with the current step if RESULT is negative."
  (when (minusp result)
    (error 'step-failed :step *step* :errno (sb-alien:get-errno)))
  result)

(defun c-exit (code)
  (libc "_exit" sb-alien:void (sb-alien:int code)))

(defun close-from (first)
  "Closes every descriptor from FIRST on."
  (when (minusp (libc "syscall" sb-alien:long
                      (sb-alien:long *sys-close-range*)
                      (sb-alien:unsigned-long first)
                      (sb-alien:unsigned-long #xffffffff)
                      (sb-alien:unsigned-long 0)))
    (loop for fd from first below 1024
          do (libc "close" sb-alien:int (sb-alien:int fd)))))

(defun write-octets (fd octets)
  (sb-sys:with-pinned-objects (octets)
    (libc "write" sb-alien:long (sb-alien:int fd)
          (sb-sys:system-area-pointer (sb-sys:vector-sap octets))
          (sb-alien:unsigned-long (length octets)))))

(defun write-string-to (fd string)
  (write-octets fd (sb-ext:string-to-octets string :external-format :utf-8)))

(defmacro with-c-string ((var string) &body body)
  "Binds VAR to the address of a NUL-terminated copy of STRING."
  (let ((alien (gensym)))
    `(let ((,alien (sb-alien:make-alien-string ,string)))
       (unwind-protect
            (let ((,var (sb-sys:sap-int (sb-alien:alien-sap ,alien))))
              ,@body)
         (sb-alien:free-alien ,alien)))))

(defmacro with-buffer ((sap size) &body body)
  "Binds SAP to SIZE zeroed bytes of foreign memory."
  (let ((alien (gensym)))
    `(let* ((,alien (sb-alien:make-alien (sb-alien:unsigned 8) ,size))
            (,sap (sb-alien:alien-sap ,alien)))
       (unwind-protect
            (progn
              (dotimes (i ,size) (setf (sb-sys:sap-ref-8 ,sap i) 0))
              ,@body)
         (sb-alien:free-alien ,alien)))))

;;; The operations of a sandbox plan

(defun relay-exit (pid)
  "Waits for PID and exits the same way."
  (loop
    (multiple-value-bind (r status)
        (handler-case (sb-posix:waitpid pid 0)
          (sb-posix:syscall-error (e)
            (if (= (sb-posix:syscall-errno e) sb-posix:eintr)
                (values 0 0)
                (c-exit 1))))
      (when (= r pid)
        (c-exit (cond ((sb-posix:wifexited status) (sb-posix:wexitstatus status))
                      ((sb-posix:wifsignaled status) (+ 128 (sb-posix:wtermsig status)))
                      (t 1)))))))

(defun op-fork-pid-namespace (uid gid)
  "The parent becomes the process between us and pid 1 of the new pid
namespace: it drops to the worker ids, closes everything and waits. A plain
fork(2): SB-POSIX:FORK would restart the finalizer thread in the parent,
which the kernel refuses once the pid namespace is unshared."
  (let ((pid (check (libc "fork" sb-alien:int))))
    (when (plusp pid)
      (when uid
        (unless (and (zerop (libc "setgroups" sb-alien:int (sb-alien:unsigned-long 0)
                                  (sb-alien:unsigned-long 0)))
                     (zerop (libc "setresgid" sb-alien:int (sb-alien:unsigned-int gid)
                                  (sb-alien:unsigned-int gid) (sb-alien:unsigned-int gid)))
                     (zerop (libc "setresuid" sb-alien:int (sb-alien:unsigned-int uid)
                                  (sb-alien:unsigned-int uid) (sb-alien:unsigned-int uid))))
          (libc "kill" sb-alien:int (sb-alien:int pid) (sb-alien:int 9))
          (c-exit 126)))
      (close-from 0)
      (relay-exit pid))))

(defun op-setattr (path set clear)
  (with-buffer (attr 32)
    (setf (sb-sys:sap-ref-64 attr 0) set
          (sb-sys:sap-ref-64 attr 8) clear)
    (with-c-string (p path)
      (check (libc "syscall" sb-alien:long
                   (sb-alien:long *sys-mount-setattr*)
                   (sb-alien:long -100)           ; AT_FDCWD
                   (sb-alien:unsigned-long p)
                   (sb-alien:unsigned-long #x8000) ; AT_RECURSIVE
                   (sb-alien:unsigned-long (sb-sys:sap-int attr))
                   (sb-alien:unsigned-long 32))))))

(defun op-rlimit (resource value)
  (with-buffer (lim 16)
    (check (libc "getrlimit" sb-alien:int (sb-alien:int resource)
                 (sb-sys:system-area-pointer lim)))
    (let ((v (min value (sb-sys:sap-ref-64 lim 8))))
      (setf (sb-sys:sap-ref-64 lim 0) v
            (sb-sys:sap-ref-64 lim 8) v)
      (check (libc "setrlimit" sb-alien:int (sb-alien:int resource)
                   (sb-sys:system-area-pointer lim))))))

(defun op-seccomp (filter)
  "FILTER is a vector of code jt jf k, four numbers per instruction."
  (let ((n (floor (length filter) 4)))
    (with-buffer (prog (* 8 n))
      (dotimes (i n)
        (let ((at (* 8 i)) (f (* 4 i)))
          (setf (sb-sys:sap-ref-16 prog at) (aref filter f)
                (sb-sys:sap-ref-8 prog (+ at 2)) (aref filter (+ f 1))
                (sb-sys:sap-ref-8 prog (+ at 3)) (aref filter (+ f 2))
                (sb-sys:sap-ref-32 prog (+ at 4)) (aref filter (+ f 3)))))
      (with-buffer (fprog 16)
        (setf (sb-sys:sap-ref-16 fprog 0) n
              (sb-sys:sap-ref-64 fprog 8) (sb-sys:sap-int prog))
        (check (libc "prctl" sb-alien:int (sb-alien:int 22) ; PR_SET_SECCOMP
                     (sb-alien:unsigned-long 2)            ; SECCOMP_MODE_FILTER
                     (sb-alien:unsigned-long (sb-sys:sap-int fprog))
                     (sb-alien:unsigned-long 0) (sb-alien:unsigned-long 0)))))))

(defun run-op (op fds)
  (destructuring-bind (code name &rest args) op
    (setf *step* code)
    (ecase name
      (:join-cgroup
       (check (write-string-to (aref fds (first args)) "0")))
      (:unshare
       (op-unshare (first args)))
      (:fork-pid-namespace
       (op-fork-pid-namespace (first args) (second args)))
      (:mount
       (destructuring-bind (source target fstype flags) args
         (check (libc "mount" sb-alien:int (sb-alien:c-string source)
                      (sb-alien:c-string target) (sb-alien:c-string fstype)
                      (sb-alien:unsigned-long flags) (sb-alien:unsigned-long 0)))))
      (:setattr
       (apply #'op-setattr args))
      (:chdir
       (check (libc "chdir" sb-alien:int (sb-alien:c-string (first args)))))
      (:sethostname
       (let ((name (first args)))
         (check (libc "sethostname" sb-alien:int (sb-alien:c-string name)
                      (sb-alien:unsigned-long (length name))))))
      (:setgroups
       (check (libc "setgroups" sb-alien:int (sb-alien:unsigned-long 0)
                    (sb-alien:unsigned-long 0))))
      (:setresgid
       (let ((g (first args)))
         (check (libc "setresgid" sb-alien:int (sb-alien:unsigned-int g)
                      (sb-alien:unsigned-int g) (sb-alien:unsigned-int g)))))
      (:setresuid
       (let ((u (first args)))
         (check (libc "setresuid" sb-alien:int (sb-alien:unsigned-int u)
                      (sb-alien:unsigned-int u) (sb-alien:unsigned-int u)))))
      (:rlimit
       (apply #'op-rlimit args))
      (:no-new-privs
       (check (libc "prctl" sb-alien:int (sb-alien:int 38) ; PR_SET_NO_NEW_PRIVS
                    (sb-alien:unsigned-long 1) (sb-alien:unsigned-long 0)
                    (sb-alien:unsigned-long 0) (sb-alien:unsigned-long 0))))
      (:seccomp
       (op-seccomp (first args))))))

;;; The child

(defconstant +step-single-thread+ 18 "Step::SingleThread")

(defun thread-count ()
  "The Threads: line of /proc/self/status. Not a listing of
/proc/self/task: DIRECTORY signals an error when a thread exits while it
resolves the entries, which is just what happens after the finalizer
thread is stopped."
  (with-open-file (s "/proc/self/status")
    (loop for line = (read-line s nil)
          while line
          when (and (> (length line) 8) (string= "Threads:" line :end2 8))
            return (parse-integer line :start 8))))

(defun single-thread ()
  "Fails the plan unless this process is down to exactly one thread. A
stopped thread has finished its Lisp work when FINALIZER-THREAD-STOP
returns, but the kernel may list it a moment longer, so wait up to a
second for it to go."
  (setf *step* +step-single-thread+)
  (loop repeat 1000
        until (= (thread-count) 1)
        do (sleep 0.001))
  (unless (= (thread-count) 1)
    (error 'step-failed :step *step* :errno 0)))

(defun use-standard-streams ()
  "New Lisp streams on descriptors 0 and 1: whatever the mother's streams
had buffered must not reach the worker."
  (let ((in (sb-sys:make-fd-stream 0 :input t :buffering :full
                                     :external-format :utf-8))
        (out (sb-sys:make-fd-stream 1 :output t :buffering :full
                                      :external-format :utf-8)))
    (setf sb-sys:*stdin* in
          sb-sys:*stdout* out
          sb-sys:*stderr* out
          sb-sys:*tty* (make-two-way-stream in out)
          *standard-input* (make-synonym-stream 'sb-sys:*stdin*)
          *standard-output* (make-synonym-stream 'sb-sys:*stdout*)
          *error-output* (make-synonym-stream 'sb-sys:*stderr*)
          *terminal-io* (make-synonym-stream 'sb-sys:*tty*)
          *query-io* (make-synonym-stream 'sb-sys:*tty*)
          *debug-io* (make-synonym-stream 'sb-sys:*tty*)
          *trace-output* (make-synonym-stream 'sb-sys:*stdout*))))

(defun now-ns ()
  "CLOCK_MONOTONIC in nanoseconds, the clock the server reads too."
  (with-buffer (ts 16)
    (libc "clock_gettime" sb-alien:int (sb-alien:int 1) (sb-sys:system-area-pointer ts))
    (+ (* (sb-sys:sap-ref-64 ts 0) 1000000000) (sb-sys:sap-ref-64 ts 8))))

(defvar *timings* '()
  "A child's time per kind of step, in nanoseconds: (NAME . NS) pairs.")

(defmacro timed (name &body body)
  "Runs BODY, adding its time to NAME in *TIMINGS*."
  (let ((t0 (gensym)) (cell (gensym)) (n (gensym)))
    `(let ((,t0 (now-ns)) (,n ,name))
       (multiple-value-prog1 (progn ,@body)
         (let ((,cell (assoc ,n *timings*)))
           (if ,cell
               (incf (cdr ,cell) (- (now-ns) ,t0))
               (push (cons ,n (- (now-ns) ,t0)) *timings*)))))))

(defun report-timings (start)
  "One line on stdout, before the worker's first answer, which the server
reads for its startup metrics and otherwise discards."
  (format t "~&maximapool-steps start=~d end=~d~:{ ~(~a~)=~d~}~%"
          start (now-ns) (mapcar (lambda (c) (list (car c) (cdr c))) (reverse *timings*)))
  (finish-output))

(defparameter *namespaces*
  '((#x00020000 . :unshare-mnt) (#x04000000 . :unshare-uts)
    (#x08000000 . :unshare-ipc) (#x40000000 . :unshare-net)
    (#x20000000 . :unshare-pid) (#x02000000 . :unshare-cgroup))
  "CLONE_NEW* flags, each with the name its own time is reported under.")

(defun op-unshare (flags)
  "Creates the namespaces in FLAGS one at a time, timing each: which of them
takes the time is worth knowing, and separate calls create the same
namespaces as one. Flags not listed are unshared together at the end."
  (dolist (ns *namespaces*)
    (when (logtest flags (car ns))
      (timed (cdr ns)
        (check (libc "unshare" sb-alien:int (sb-alien:int (car ns)))))
      (setf flags (logandc2 flags (car ns)))))
  (unless (zerop flags)
    (timed :unshare-other
      (check (libc "unshare" sb-alien:int (sb-alien:int flags))))))

(defun child (request fds in-cgroup)
  "Becomes the worker; returns only if every step succeeded. IN-CGROUP: it
was created in its cgroup, so it skips joining it."
  (let ((report (aref fds 0))
        (start (now-ns)))
    (setf *timings* '())
    (handler-case
        (progn
          (libc "close" sb-alien:int (sb-alien:int 3))
          (timed :threads
            ;; A child cloned into its cgroup has no finalizer thread to
            ;; stop (and stopping none fails).
            (unless in-cgroup
              (sb-impl::finalizer-thread-stop))
            (single-thread))
          (sb-posix:setsid)
          (libc "dup2" sb-alien:int (sb-alien:int (aref fds (getf request :stdin)))
                (sb-alien:int 0))
          (libc "dup2" sb-alien:int (sb-alien:int (aref fds (getf request :stdout)))
                (sb-alien:int 1))
          (libc "dup2" sb-alien:int
                (sb-alien:int (let ((e (getf request :stderr)))
                                (if e (aref fds e) 1)))
                (sb-alien:int 2))
          ;; The plan enters the working directory after dropping to the
          ;; worker's uid: the directory is private to that uid.
          (dolist (op (getf request :ops))
            (unless (and in-cgroup (eq (second op) :join-cgroup))
              (timed (second op) (run-op op fds))))
          ;; Nothing may have started a thread before the plan was done.
          (timed :threads (single-thread)))
      (error (e)
        (let ((errno (if (typep e 'step-failed) (failed-errno e) 0)))
          (write-octets report (coerce (list (min *step* 255) (min errno 255))
                                       '(vector (unsigned-byte 8))))
          (c-exit 127))))
    (close-from 3)
    (when *worker-gc-bytes*
      (setf (sb-ext:bytes-consed-between-gcs) *worker-gc-bytes*))
    (loop for (name . value) in (getf request :env)
          do (sb-posix:setenv name value 1))
    (let ((argv (getf request :exec)))
      (when argv
        (exec-program argv)))
    (timed :restart-threads (sb-impl::finalizer-thread-start))
    (setf *default-pathname-defaults*
          (pathname (concatenate 'string (string-right-trim "/" (getf request :cwd)) "/")))
    (use-standard-streams)
    (report-timings start)))

(defun exec-program (argv)
  "Replaces the child with ARGV; exits if that fails."
  (let ((strings (mapcar #'sb-alien:make-alien-string argv)))
    (with-buffer (vector (* 8 (1+ (length argv))))
      (loop for s in strings
            for at from 0 by 8
            do (setf (sb-sys:sap-ref-64 vector at) (sb-sys:sap-int (sb-alien:alien-sap s))))
      (libc "execv" sb-alien:int (sb-alien:c-string (first argv))
            (sb-sys:system-area-pointer vector))
      (c-exit 127))))

;;; The mother

(defconstant +max-message+ (* 1024 1024))
(defconstant +max-fds+ 16)

(defvar *data* nil "The receive buffer, allocated once.")

(defun receive (socket)
  "One message from SOCKET: its text and the descriptors that came with it,
or NIL when the server has closed the socket."
  (unless *data*
    (setf *data* (sb-alien:make-alien (sb-alien:unsigned 8) +max-message+)))
  (let ((data (sb-alien:alien-sap *data*)))
    (with-buffer (control 256)
      (with-buffer (iov 16)
        (with-buffer (msg 56)
          (setf (sb-sys:sap-ref-64 iov 0) (sb-sys:sap-int data)
                (sb-sys:sap-ref-64 iov 8) +max-message+
                (sb-sys:sap-ref-64 msg 16) (sb-sys:sap-int iov)
                (sb-sys:sap-ref-64 msg 24) 1
                (sb-sys:sap-ref-64 msg 32) (sb-sys:sap-int control)
                (sb-sys:sap-ref-64 msg 40) 256)
          (let ((n (libc "recvmsg" sb-alien:long (sb-alien:int socket)
                         (sb-sys:system-area-pointer msg)
                         (sb-alien:int #x40000000)))) ; MSG_CMSG_CLOEXEC
            (cond ((zerop n) nil)
                  ((minusp n)
                   (if (= (sb-alien:get-errno) sb-posix:eintr)
                       (values "" #())
                       (error "recvmsg: ~a" (sb-int:strerror (sb-alien:get-errno)))))
                  (t
                   (let ((octets (make-array n :element-type '(unsigned-byte 8)))
                         (fds '())
                         (controllen (sb-sys:sap-ref-64 msg 40)))
                     (dotimes (i n) (setf (aref octets i) (sb-sys:sap-ref-8 data i)))
                     ;; struct cmsghdr { size_t len; int level; int type; data }
                     (loop with at = 0
                           while (<= (+ at 16) controllen)
                           do (let ((len (sb-sys:sap-ref-64 control at)))
                                (when (< len 16) (return))
                                (when (and (= (sb-sys:sap-ref-32 control (+ at 8)) 1)    ; SOL_SOCKET
                                           (= (sb-sys:sap-ref-32 control (+ at 12)) 1)) ; SCM_RIGHTS
                                  (dotimes (i (floor (- len 16) 4))
                                    (push (sb-sys:signed-sap-ref-32 control (+ at 16 (* 4 i)))
                                          fds)))
                                (incf at (* 8 (ceiling len 8)))))
                     (values (sb-ext:octets-to-string octets :external-format :utf-8)
                             (coerce (nreverse fds) 'vector)))))))))))

(defun reply (socket form)
  (write-string-to socket (let ((*package* (find-package :maximapool-mother)))
                            (prin1-to-string form))))

(defun reap ()
  (loop
    (let ((pid (handler-case (sb-posix:waitpid -1 sb-posix:wnohang)
                 (sb-posix:syscall-error () 0))))
      (unless (plusp pid) (return)))))

(defun readable-p (socket timeout-ms)
  (with-buffer (pfd 8)
    (setf (sb-sys:signed-sap-ref-32 pfd 0) socket
          (sb-sys:sap-ref-16 pfd 4) 1)  ; POLLIN
    (plusp (libc "poll" sb-alien:int (sb-sys:system-area-pointer pfd)
                 (sb-alien:unsigned-long 1) (sb-alien:int timeout-ms)))))

(defun keep-capabilities (mask)
  "Lowers the effective and permitted capabilities to those in MASK (bits
0-31) and drops the inheritable ones."
  (with-buffer (header 8)
    (with-buffer (data 24)
      (setf (sb-sys:sap-ref-32 header 0) #x20080522) ; _LINUX_CAPABILITY_VERSION_3
      (when (zerop (libc "capget" sb-alien:int (sb-sys:system-area-pointer header)
                         (sb-sys:system-area-pointer data)))
        (let ((permitted (logand mask (sb-sys:sap-ref-32 data 4))))
          (setf (sb-sys:sap-ref-32 data 0) permitted
                (sb-sys:sap-ref-32 data 4) permitted
                (sb-sys:sap-ref-32 data 8) 0
                (sb-sys:sap-ref-32 data 12) 0
                (sb-sys:sap-ref-32 data 16) 0
                (sb-sys:sap-ref-32 data 20) 0)
          (when (minusp (libc "capset" sb-alien:int (sb-sys:system-area-pointer header)
                              (sb-sys:system-area-pointer data)))
            (error "capset: ~a" (sb-int:strerror (sb-alien:get-errno)))))))))

(defun parse (text)
  (let ((*read-eval* nil)
        (*package* (find-package :maximapool-mother)))
    (read-from-string text)))

(defvar *sys-clone3* nil "clone3's system call number, if it may be used.")
(defvar *tid-offset* nil
  "Where glibc keeps a thread's kernel id in its thread structure, as found
by FIND-TID-OFFSET; NIL if workers are not cloned into their cgroups.")
(defvar *clone3-note* nil "A note for the next reply.")

(defun pthread-self ()
  (libc "pthread_self" sb-alien:unsigned-long))

(defun tid-offsets (pthread tid)
  "Offsets in the first 1536 bytes of glibc's thread structure PTHREAD that
hold TID."
  (loop for off from 0 below 1536 by 4
        when (= tid (sb-sys:sap-ref-32 (sb-sys:int-sap pthread) off))
          collect off))

(defun after-fork-address ()
  (sb-sys:find-foreign-symbol-address "sb_posix_after_fork"))

(defun find-tid-offset ()
  "The offset of the thread id in glibc's thread structure: the one place
that holds it in both the main thread and the finalizer thread. Returns NIL
and a reason if there is no single such place, or this SBCL lacks what
CLONE-INTO-CGROUP calls."
  (unless (and (fboundp 'sb-thread::%dispose-thread-structs)
               (fboundp 'sb-thread::avl-count)
               (boundp 'sb-thread::*all-threads*)
               (fboundp 'sb-thread::thread-os-thread)
               (fboundp 'sb-thread::thread-os-tid)
               (boundp 'sb-impl::*finalizer-thread*)
               (after-fork-address))
    (return-from find-tid-offset (values nil "this SBCL lacks what the clone needs")))
  (let ((thread nil))
    ;; The finalizer thread may take a moment to start.
    (loop repeat 1000
          do (setf thread sb-impl::*finalizer-thread*)
          until (and (typep thread 'sb-thread:thread)
                     (plusp (or (sb-thread::thread-os-tid thread) 0)))
          do (sleep 0.001))
    (unless (and (typep thread 'sb-thread:thread)
                 (plusp (or (sb-thread::thread-os-tid thread) 0)))
      (return-from find-tid-offset (values nil "no finalizer thread to check the thread id offset with")))
    (let ((both (intersection (tid-offsets (pthread-self) (sb-posix:getpid))
                              (tid-offsets (sb-thread::thread-os-thread thread)
                                           (sb-thread::thread-os-tid thread)))))
      (if (= 1 (length both))
          (first both)
          (values nil (format nil "glibc's thread id offset is not clear (candidates ~a)" both))))))

(defun clone-into-cgroup (dirfd)
  "SB-POSIX:FORK, but with clone3(CLONE_INTO_CGROUP): the child starts in
the cgroup DIRFD. Returns the pid (0 in the child), or NIL and the errno if
clone3 failed. SB-POSIX:FORK also holds SBCL's thread creation lock; here
nothing else creates threads."
  (when (progn
          (sb-impl::finalizer-thread-stop)
          ;; As SB-POSIX:FORK: dead threads must not be left to the child.
          (sb-thread::%dispose-thread-structs)
          (> (sb-thread::avl-count sb-thread::*all-threads*) 1))
    (sb-impl::finalizer-thread-start)
    (error "Cannot fork with multiple threads running."))
  (sb-sys:without-interrupts
    (multiple-value-bind (pid errno)
        (with-buffer (args 88)                          ; struct clone_args
          (setf (sb-sys:sap-ref-64 args 0) (logior #x200000000 ; CLONE_INTO_CGROUP
                                                   #x01000000) ; CLONE_CHILD_SETTID
                (sb-sys:sap-ref-64 args 16) (+ (pthread-self) *tid-offset*) ; child_tid
                (sb-sys:sap-ref-64 args 32) 17          ; exit_signal: SIGCHLD
                (sb-sys:sap-ref-64 args 80) dirfd)      ; cgroup
          (let ((pid (libc "syscall" sb-alien:long (sb-alien:long *sys-clone3*)
                           (sb-alien:unsigned-long (sb-sys:sap-int args))
                           (sb-alien:unsigned-long 88))))
            (values pid (sb-alien:get-errno))))
      (cond ((zerop pid)
             ;; Unlike SB-POSIX:FORK, the child does not start a finalizer
             ;; thread only to stop it again before its plan.
             (sb-alien:alien-funcall
              (sb-alien:sap-alien (sb-sys:int-sap (after-fork-address)) (function sb-alien:void)))
             0)
            (t
             (sb-impl::finalizer-thread-start)
             (if (minusp pid) (values nil errno) pid))))))

(defun spawn (request fds)
  "Forks for REQUEST. Returns the pid (0 in the child) and whether the
child was created in its cgroup."
  (let ((cgroup (getf request :cgroup)))
    (when (and cgroup *tid-offset*)
      (multiple-value-bind (pid errno) (clone-into-cgroup (aref fds cgroup))
        (when pid
          (return-from spawn (values pid t)))
        ;; Whatever the reason, it would be the same next time.
        (setf *tid-offset* nil
              *clone3-note* (format nil "clone3 into the worker cgroup failed (~a); ~
                                         workers join their cgroups after the fork from now on"
                                    (sb-int:strerror errno)))))
    (values (sb-posix:fork) nil)))

(defun run (socket &key (close-range 436) (mount-setattr 442) clone3 (capabilities 0)
                      (unshare 0))
  "Serves fork requests on SOCKET. Returns only in a child, which then goes
on as a worker."
  (setf *sys-close-range* close-range
        *sys-mount-setattr* mount-setattr)
  ;; The mother must not outlive the server.
  (libc "prctl" sb-alien:int (sb-alien:int 1) ; PR_SET_PDEATHSIG
        (sb-alien:unsigned-long 9) (sb-alien:unsigned-long 0)
        (sb-alien:unsigned-long 0) (sb-alien:unsigned-long 0))
  ;; Capabilities are per thread: lower them with the finalizer thread
  ;; stopped, so that the one started again inherits the lowered set.
  (sb-impl::finalizer-thread-stop)
  (keep-capabilities capabilities)
  ;; Namespaces the workers share (UNSHARE, CLONE_NEW* flags): the plans
  ;; leave them out. Namespaces are per thread too.
  (unless (zerop unshare)
    (when (minusp (libc "unshare" sb-alien:int (sb-alien:int unshare)))
      (reply socket (list :error (format nil "cannot create the workers' shared namespaces (unshare ~a): ~a"
                                         unshare (sb-int:strerror (sb-alien:get-errno)))))
      (c-exit 1)))
  (sb-impl::finalizer-thread-start)
  ;; Every page the mother touches is shared with, and so charged to, the
  ;; workers forked after it. With SBCL's default of collecting every 50 MB
  ;; or so, even the little it allocates per request would spread over
  ;; fresh pages; a small nursery keeps reusing the same few.
  (setf *worker-gc-bytes* (sb-ext:bytes-consed-between-gcs)
        (sb-ext:bytes-consed-between-gcs) (* 2 1024 1024))
  (setf *sys-clone3* clone3)
  (let ((how (if clone3
                 (multiple-value-bind (offset why) (find-tid-offset)
                   (setf *tid-offset* offset)
                   (if offset
                       "workers are cloned straight into their cgroups"
                       (format nil "workers join their cgroups after the fork: ~a" why)))
                 "workers join their cgroups after the fork: no clone3")))
    (reply socket (list :ready (sb-posix:getpid) how)))
  (loop
    (reap)
    (when (readable-p socket 200)
      (multiple-value-bind (text fds) (receive socket)
        (unless text
          (c-exit 0))
        (when (plusp (length text))
          (let ((request nil))
            (handler-case
                (progn
                  (setf request (parse text))
                  (unless (and (consp request) (eq (first request) :spawn)
                               (plusp (length fds)))
                    (error "malformed request"))
                  (multiple-value-bind (pid in-cgroup) (spawn (rest request) fds)
                    (cond ((zerop pid)
                           (child (rest request) fds in-cgroup)
                           (return-from run nil))
                          (*clone3-note*
                           (reply socket (list :forked pid *clone3-note*))
                           (setf *clone3-note* nil))
                          (t
                           (reply socket (list :forked pid))))))
              (error (e)
                (reply socket (list :error (princ-to-string e)))))
            (loop for fd across fds
                  do (libc "close" sb-alien:int (sb-alien:int fd)))))))))
