------------------------------ MODULE Failover ------------------------------
(***************************************************************************)
(* The failover rules of pgprox, as a model a checker can exhaust.         *)
(*                                                                         *)
(* One client session runs a short program of transactions through the     *)
(* proxy. The proxy pools one upstream connection at a time, the way       *)
(* transaction pooling does. Two servers start as primary and replica; a   *)
(* server can crash, the control plane can promote the replica, a crashed  *)
(* server can come back as a replica, and replication is asynchronous, so  *)
(* a promotion can lose commits the old primary acknowledged.              *)
(*                                                                         *)
(* What is checked is what the proxy *tells* the client, against what the  *)
(* servers actually did:                                                   *)
(*                                                                         *)
(*   - a transaction reported rolled back left no write anywhere, ever;    *)
(*   - a transaction reported committed was committed somewhere;           *)
(*   - no server ever commits part of a client transaction;                *)
(*   - no transaction is committed twice, so no replay duplicated it.      *)
(*                                                                         *)
(* Durability across a promotion is the database's job (synchronous        *)
(* replication), not the proxy's, so "committed somewhere" is checked      *)
(* against the history of commits rather than the surviving log.           *)
(*                                                                         *)
(* Four switches exist so the model can be shown to have teeth: each one, *)
(* set the unsafe way, must produce a counterexample. See the .cfg files.  *)
(*                                                                         *)
(*   EmulateAbort   the proxy keeps an aborted-transaction state after the *)
(*                  upstream dies mid-transaction (the design: TRUE).      *)
(*   ReplayRefused  a lone autocommit write the server refused with 25006  *)
(*                  is parked and replayed on the new primary (opt-in).    *)
(*   ReplayUnknown  a write whose outcome is unknown is replayed (unsafe;  *)
(*                  the design never does this: FALSE).                    *)
(*   UpstreamTimeout  upstream sockets carry TCP_USER_TIMEOUT, so a dead   *)
(*                  host is noticed (the design: TRUE). FALSE breaks only  *)
(*                  liveness: a request can wait on a crashed host forever.*)
(*                                                                         *)
(* Out of scope: the extended protocol's drain to Sync and COPY's drain to *)
(* CopyDone (a statement here is one round trip), several sessions, and a  *)
(* split brain where the old primary returns still writable. The last is   *)
(* fenced by the control plane; the proxy only ever routes to the primary  *)
(* a grant named or to an answer the control plane gave.                   *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS
    Servers,        \* e.g. {"a", "b"}
    GrantPrimary,   \* the primary the session's grant names
    Program,        \* the client's transactions, in order
    Kind,           \* Kind[t] \in {"auto", "tx"}
    EmulateAbort,
    ReplayRefused,
    ReplayUnknown,
    UpstreamTimeout,
    MaxCrashes

None == "none"

Txns == {Program[i] : i \in 1..Len(Program)}
Writes(t) == IF Kind[t] = "auto" THEN {<<t, 1>>} ELSE {<<t, 1>>, <<t, 2>>}
AllWrites == UNION {Writes(t) : t \in Txns}

NoW == <<"-", 0>>   \* the write field of a request that carries none

Ops == {"begin", "write", "commit", "rollback"}
Req == [op : Ops, w : AllWrites \cup {NoW}]
NoReq == [op |-> None, w |-> NoW]

Conn == [srv : Servers, alive : BOOLEAN, open : BOOLEAN, failed : BOOLEAN,
         ws : SUBSET AllWrites]
NoConn == [srv |-> None, alive |-> FALSE, open |-> FALSE, failed |-> FALSE, ws |-> {}]

ClientReplies == {"ok", "err_rb", "err_unknown", "closed"}

VARIABLES
    \* The database and the control plane.
    role,       \* role[s] \in {"primary", "replica", "down"}
    cp,         \* the server the control plane names as primary
    log,        \* log[s]: the commits server s holds, in order
    history,    \* every commit any server performed, in order (never shrinks)
    crashes,
    \* The upstream connection and what is on it.
    conn,       \* a Conn, or NoConn
    inflight,   \* the request sent on conn and not yet answered, or NoReq
    sresp,      \* the server's answer, not yet read: None, "ok", "refused", "rb"
    \* The proxy's own session state.
    ptx,        \* what the client believes: "idle", "intx", "aborted", "dead"
    pinned,     \* session state lives on the connection (temp tables, LISTEN)
    override,   \* the primary a topology refresh named, or None
    told,       \* every primary a topology refresh has ever named (history)
    suspect,    \* the probe finds the target is not a working primary
    parked,     \* a refused autocommit write waiting to be replayed, or NoReq
    parkedFrom, \* the server that refused it
    preq,       \* the client's request, received and not yet handled
    creply,     \* the reply the client has not read yet, or None
    \* The client.
    pc,         \* index into Program
    step,       \* statement within the current transaction
    last,       \* the client's last request
    awaiting,   \* the client is waiting for a reply
    rbPending,  \* a well-behaved client owes a ROLLBACK after an error
    outcome     \* outcome[t] \in {None, "ok", "rolledback", "unknown"}

vars == <<role, cp, log, history, crashes, conn, inflight, sresp, ptx, pinned,
          override, told, suspect, parked, parkedFrom, preq, creply, pc, step,
          last, awaiting, rbPending, outcome>>

Target == IF override = None THEN GrantPrimary ELSE override

-----------------------------------------------------------------------------
(* Initial state *)

Init ==
    /\ role = [s \in Servers |-> IF s = GrantPrimary THEN "primary" ELSE "replica"]
    /\ cp = GrantPrimary
    /\ log = [s \in Servers |-> <<>>]
    /\ history = <<>>
    /\ crashes = 0
    /\ conn = NoConn
    /\ inflight = NoReq
    /\ sresp = None
    /\ ptx = "idle"
    /\ pinned \in BOOLEAN
    /\ override = None
    /\ told = {}
    /\ suspect = FALSE
    /\ parked = NoReq
    /\ parkedFrom = None
    /\ preq = NoReq
    /\ creply = None
    /\ pc = 1
    /\ step = 0
    /\ last = NoReq
    /\ awaiting = FALSE
    /\ rbPending = FALSE
    /\ outcome = [t \in Txns |-> None]

-----------------------------------------------------------------------------
(* The client *)

Cur == Program[pc]

Stmt(t, st) ==
    IF Kind[t] = "auto" THEN [op |-> "write", w |-> <<t, 1>>]
    ELSE CASE st = 0 -> [op |-> "begin", w |-> NoW]
           [] st = 1 -> [op |-> "write", w |-> <<t, 1>>]
           [] st = 2 -> [op |-> "write", w |-> <<t, 2>>]
           [] st = 3 -> [op |-> "commit", w |-> NoW]

ClientSend ==
    /\ pc <= Len(Program)
    /\ ~awaiting
    /\ LET r == IF rbPending THEN [op |-> "rollback", w |-> NoW]
                ELSE Stmt(Cur, step)
       IN /\ preq' = r
          /\ last' = r
    /\ awaiting' = TRUE
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, ptx,
                   pinned, override, told, suspect, parked, parkedFrom, creply, pc,
                   step, rbPending, outcome>>

\* The first verdict the client hears about a transaction is the one kept: a
\* later "ok" for a COMMIT after an ignored error must not hide that it was
\* told the transaction rolled back.
Verdict(v) == outcome' = [outcome EXCEPT ![Cur] = IF @ = None THEN v ELSE @]

NextTxn == /\ pc' = pc + 1 /\ step' = 0 /\ rbPending' = FALSE

Ends == Kind[Cur] = "auto" \/ last.op \in {"commit", "rollback"}

ClientRecv ==
    /\ creply /= None
    /\ awaiting' = FALSE
    /\ creply' = None
    /\ CASE creply = "closed" ->
              /\ Verdict("unknown")
              /\ pc' = Len(Program) + 1
              /\ UNCHANGED <<step, rbPending>>
         [] creply = "ok" ->
              IF Ends
              THEN /\ IF last.op = "rollback" THEN Verdict("rolledback")
                      ELSE Verdict("ok")
                   /\ NextTxn
              ELSE /\ step' = step + 1
                   /\ UNCHANGED <<pc, rbPending, outcome>>
         [] creply = "err_rb" ->
              /\ Verdict("rolledback")
              /\ IF Ends
                 THEN NextTxn
                 \* Mid-transaction: a well-behaved client rolls back; a
                 \* careless one carries on as if nothing happened.
                 ELSE \/ /\ rbPending' = TRUE
                         /\ UNCHANGED <<pc, step>>
                      \/ /\ step' = step + 1
                         /\ UNCHANGED <<pc, rbPending>>
         [] creply = "err_unknown" ->
              /\ Verdict("unknown")
              /\ NextTxn
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, ptx,
                   pinned, override, told, suspect, parked, parkedFrom, preq, last>>

-----------------------------------------------------------------------------
(* The proxy *)

Fresh(s) == [srv |-> s, alive |-> TRUE, open |-> FALSE, failed |-> FALSE, ws |-> {}]

\* The aborted-transaction emulation: answered here, never sent upstream.
AnswerAborted ==
    /\ preq /= NoReq
    /\ ptx = "aborted"
    /\ creply' = IF preq.op = "rollback" THEN "ok" ELSE "err_rb"
    /\ ptx' = IF preq.op \in {"commit", "rollback"} THEN "idle" ELSE "aborted"
    /\ preq' = NoReq
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, pinned,
                   override, told, suspect, parked, parkedFrom, pc, step, last,
                   awaiting, rbPending, outcome>>

AnswerDead ==
    /\ preq /= NoReq
    /\ ptx = "dead"
    /\ creply' = "closed"
    /\ preq' = NoReq
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, ptx,
                   pinned, override, told, suspect, parked, parkedFrom, pc, step, last,
                   awaiting, rbPending, outcome>>

\* Forward on the held connection, or acquire one first. A new acquire waits
\* while the target is suspect: the hold. Nothing has been sent, so waiting
\* is always safe.
Forward ==
    /\ preq /= NoReq
    /\ ptx \in {"idle", "intx"}
    /\ inflight = NoReq
    /\ \/ /\ conn = NoConn
          /\ ~suspect
          /\ conn' = Fresh(Target)
       \/ /\ conn /= NoConn
          /\ conn.alive
          /\ UNCHANGED conn
    /\ inflight' = preq
    /\ sresp' = None
    /\ preq' = NoReq
    /\ UNCHANGED <<role, cp, log, history, crashes, ptx, pinned, override, told,
                   suspect, parked, parkedFrom, creply, pc, step, last,
                   awaiting, rbPending, outcome>>

\* A parked write is sent again once a probe finds the target a working
\* primary: a new one the control plane named, or the old one back in charge.
Replay ==
    /\ parked /= NoReq
    /\ conn = NoConn
    /\ ~suspect
    /\ conn' = Fresh(Target)
    /\ inflight' = parked
    /\ sresp' = None
    /\ parked' = NoReq
    /\ parkedFrom' = None
    /\ UNCHANGED <<role, cp, log, history, crashes, ptx, pinned, override, told,
                   suspect, preq, creply, pc, step, last, awaiting, rbPending,
                   outcome>>

AfterDeath == IF EmulateAbort THEN "aborted" ELSE "idle"

\* What the client is told when the upstream dies, from what the proxy knows
\* and nothing else: what it believes the client's status is, whether the
\* session is pinned, and which request was in flight (None for none). A
\* pure operator, so the table it makes can be printed and compared with the
\* Rust that implements it (DeathTable.tla, scripts/check-tla.sh).
DeathVerdict(p, pin, op) ==
    IF op = None
    THEN \* Idle on the connection: in a transaction, or pinned between them.
         [reply |-> None,
          ptx |-> CASE pin -> "dead"
                    [] p = "intx" -> AfterDeath
                    [] OTHER -> p]
    ELSE CASE pin ->
                [reply |-> "closed", ptx |-> "dead"]
           [] op = "rollback" ->
                \* The transaction is gone either way, which is what was asked.
                [reply |-> "ok", ptx |-> "idle"]
           [] op = "begin" \/ (p = "intx" /\ op = "write") ->
                \* Certainly rolled back: no COMMIT was sent. A BEGIN in
                \* flight counts, because the client believes it is inside.
                [reply |-> "err_rb", ptx |-> AfterDeath]
           [] OTHER ->
                \* An autocommit write or a COMMIT: it may have committed.
                [reply |-> "err_unknown", ptx |-> "idle"]

\* What the client is told when a held request reaches the hold's deadline.
\* Nothing held was ever sent, so the answer is the definite one.
HoldVerdict(p, op) ==
    [reply |-> "err_rb", ptx |-> IF op = "begin" THEN AfterDeath ELSE p]

\* The hold has a deadline. Nothing held was ever run, so the answer is the
\* definite one: it did not happen.
HoldTimeout ==
    \/ /\ parked /= NoReq
       /\ parked' = NoReq
       /\ parkedFrom' = None
       /\ creply' = "err_rb"
       /\ UNCHANGED preq
       /\ UNCHANGED ptx
    \/ /\ preq /= NoReq
       /\ ptx \in {"idle", "intx"}
       /\ conn = NoConn
       /\ suspect
       /\ preq' = NoReq
       \* A BEGIN that never ran still leaves the client believing it is in a
       \* transaction, and a session that survives must not let what follows
       \* run as autocommit: under plain Postgres the connection would be gone.
       /\ creply' = HoldVerdict(ptx, preq.op).reply
       /\ ptx' = HoldVerdict(ptx, preq.op).ptx
       /\ UNCHANGED <<parked, parkedFrom>>
HoldTimeoutRest ==
    UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp,
                pinned, override, told, suspect, pc, step, last, awaiting,
                rbPending, outcome>>

\* The connection goes back to the pool at ReadyForQuery('I'), unless pinned.
Released(c) == IF c.open \/ pinned THEN c ELSE NoConn

ProxyRecv ==
    /\ conn /= NoConn
    /\ conn.alive
    /\ sresp /= None
    /\ inflight' = NoReq
    /\ sresp' = None
    /\ CASE sresp = "ok" ->
              /\ creply' = "ok"
              /\ ptx' = CASE inflight.op = "begin" -> "intx"
                          [] inflight.op \in {"commit", "rollback"} -> "idle"
                          [] OTHER -> ptx
              /\ conn' = Released(conn)
              /\ UNCHANGED <<parked, parkedFrom, suspect>>
         [] sresp = "refused" /\ ~conn.open /\ ReplayRefused /\ ~pinned ->
              \* Postgres refused a lone autocommit write before running it.
              \* The refusal is itself evidence the target is not a primary,
              \* so the session holds until a probe says otherwise.
              /\ parked' = inflight
              /\ parkedFrom' = conn.srv
              /\ conn' = NoConn
              /\ suspect' = TRUE
              /\ UNCHANGED <<creply, ptx>>
         [] sresp = "refused" ->
              \* Inside a transaction the server's own transaction is now
              \* failed and will refuse until ROLLBACK; the proxy relays.
              /\ creply' = "err_rb"
              /\ conn' = Released(conn)
              /\ UNCHANGED <<ptx, parked, parkedFrom, suspect>>
         [] sresp = "rb" ->
              /\ creply' = "err_rb"
              /\ ptx' = "idle"
              /\ conn' = Released(conn)
              /\ UNCHANGED <<parked, parkedFrom, suspect>>
    /\ UNCHANGED <<role, cp, log, history, crashes, pinned, override, told,
                   preq, pc, step, last, awaiting, rbPending, outcome>>

ProxyDeath ==
    /\ conn /= NoConn
    /\ ~conn.alive
    /\ conn' = NoConn
    /\ inflight' = NoReq
    /\ sresp' = None
    /\ IF /\ ReplayUnknown /\ ~pinned /\ ptx = "idle"
          /\ inflight.op \in {"write", "commit"}
       THEN /\ parked' = inflight
            /\ parkedFrom' = conn.srv
            /\ UNCHANGED <<creply, ptx>>
       ELSE LET v == DeathVerdict(ptx, pinned, inflight.op)
            IN \* No request in flight: no one is waiting, so nothing is said,
               \* and a reply already queued for the client stays queued.
               /\ creply' = IF v.reply = None THEN creply ELSE v.reply
               /\ ptx' = v.ptx
               /\ UNCHANGED <<parked, parkedFrom>>
    /\ UNCHANGED <<role, cp, log, history, crashes, pinned, override, told, suspect,
                   preq, pc, step, last, awaiting, rbPending, outcome>>

\* The demotion probe, and the suspect state of M111: a target that is down
\* or in recovery is not a working primary.
Probe ==
    /\ suspect' = (role[Target] /= "primary")
    /\ suspect' /= suspect
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, ptx,
                   pinned, override, told, parked, parkedFrom, preq, creply, pc, step,
                   last, awaiting, rbPending, outcome>>

\* RefreshTopology: an override is taken only from the control plane, and
\* only when its answer differs from the current target.
LearnOverride ==
    /\ cp /= Target
    /\ role[cp] = "primary"
    /\ override' = cp
    /\ told' = told \cup {cp}
    /\ UNCHANGED <<role, cp, log, history, crashes, conn, inflight, sresp, ptx,
                   pinned, suspect, parked, parkedFrom, preq, creply, pc, step,
                   last, awaiting, rbPending, outcome>>

\* Once the control plane has named another primary, a connection to the old
\* one is closed rather than left to keep writing to it.
RetireOld ==
    /\ conn /= NoConn
    /\ conn.alive
    /\ conn.srv /= Target
    /\ conn' = [conn EXCEPT !.alive = FALSE]
    /\ sresp' = None
    /\ UNCHANGED <<role, cp, log, history, crashes, inflight, ptx, pinned,
                   override, told, suspect, parked, parkedFrom, preq, creply, pc,
                   step, last, awaiting, rbPending, outcome>>

\* TCP_USER_TIMEOUT and keepalives on the upstream socket: a connection to a
\* host that is gone is declared dead rather than waited on. Without this
\* step the liveness check finds a request that hangs forever on a crashed
\* host, which is the 15-minute kernel retransmit wait M111 removes.
TcpUserTimeout ==
    /\ UpstreamTimeout
    /\ conn /= NoConn
    /\ conn.alive
    /\ role[conn.srv] = "down"
    /\ conn' = [conn EXCEPT !.alive = FALSE]
    /\ sresp' = None
    /\ UNCHANGED <<role, cp, log, history, crashes, inflight, ptx, pinned,
                   override, told, suspect, parked, parkedFrom, preq, creply, pc,
                   step, last, awaiting, rbPending, outcome>>

-----------------------------------------------------------------------------
(* The servers *)

Commit(s, entry) ==
    /\ log' = [log EXCEPT ![s] = Append(@, entry)]
    /\ history' = Append(history, entry)

ServerProcess ==
    /\ conn /= NoConn
    /\ conn.alive
    /\ inflight /= NoReq
    /\ sresp = None
    /\ role[conn.srv] /= "down"
    /\ LET s == conn.srv
           r == inflight
           primary == role[s] = "primary"
       IN CASE r.op = "begin" ->
                 /\ conn' = [conn EXCEPT !.open = TRUE, !.failed = FALSE, !.ws = {}]
                 /\ sresp' = "ok"
                 /\ UNCHANGED <<log, history>>
            [] r.op = "write" /\ conn.open /\ (conn.failed \/ ~primary) ->
                 \* 25P02 in a failed transaction, or 25006 on a standby.
                 /\ conn' = [conn EXCEPT !.failed = TRUE]
                 /\ sresp' = "refused"
                 /\ UNCHANGED <<log, history>>
            [] r.op = "write" /\ conn.open ->
                 /\ conn' = [conn EXCEPT !.ws = @ \cup {r.w}]
                 /\ sresp' = "ok"
                 /\ UNCHANGED <<log, history>>
            [] r.op = "write" /\ ~primary ->
                 \* 25006: refused before it ran.
                 /\ sresp' = "refused"
                 /\ UNCHANGED <<conn, log, history>>
            [] r.op = "write" ->
                 /\ Commit(s, {r.w})
                 /\ sresp' = "ok"
                 /\ UNCHANGED conn
            [] r.op = "commit" /\ conn.open ->
                 /\ IF ~conn.failed /\ conn.ws /= {}
                    THEN Commit(s, conn.ws)
                    ELSE UNCHANGED <<log, history>>
                 /\ sresp' = IF conn.failed THEN "rb" ELSE "ok"
                 /\ conn' = [conn EXCEPT !.open = FALSE, !.failed = FALSE, !.ws = {}]
            [] r.op = "commit" ->
                 \* WARNING: there is no transaction in progress.
                 /\ sresp' = "ok"
                 /\ UNCHANGED <<conn, log, history>>
            [] r.op = "rollback" ->
                 /\ conn' = [conn EXCEPT !.open = FALSE, !.failed = FALSE, !.ws = {}]
                 /\ sresp' = "ok"
                 /\ UNCHANGED <<log, history>>
    /\ UNCHANGED <<role, cp, crashes, inflight, ptx, pinned, override, told, suspect,
                   parked, parkedFrom, preq, creply, pc, step, last, awaiting,
                   rbPending, outcome>>

\* A crash can land anywhere, including after a commit and before its answer
\* is read: the answer is lost with the connection.
Crash(s) ==
    /\ crashes < MaxCrashes
    /\ role[s] /= "down"
    /\ role' = [role EXCEPT ![s] = "down"]
    /\ crashes' = crashes + 1
    /\ IF conn /= NoConn /\ conn.srv = s
       THEN /\ conn' = [conn EXCEPT !.alive = FALSE]
            /\ sresp' = None
       ELSE UNCHANGED <<conn, sresp>>
    /\ UNCHANGED <<cp, log, history, inflight, ptx, pinned, override, told, suspect,
                   parked, parkedFrom, preq, creply, pc, step, last, awaiting,
                   rbPending, outcome>>

\* The control plane promotes a replica, whatever it has replayed so far.
Promote(r) ==
    /\ role[cp] = "down"
    /\ role[r] = "replica"
    /\ role' = [role EXCEPT ![r] = "primary"]
    /\ cp' = r
    /\ UNCHANGED <<log, history, crashes, conn, inflight, sresp, ptx, pinned,
                   override, told, suspect, parked, parkedFrom, preq, creply, pc,
                   step, last, awaiting, rbPending, outcome>>

\* Asynchronous replication: a replica catches up to the primary, which also
\* stands for pg_rewind when an old primary rejoins.
Replicate(r) ==
    /\ role[r] = "replica"
    /\ role[cp] = "primary"
    /\ log[r] /= log[cp]
    /\ log' = [log EXCEPT ![r] = log[cp]]
    /\ UNCHANGED <<role, cp, history, crashes, conn, inflight, sresp, ptx,
                   pinned, override, told, suspect, parked, parkedFrom, preq, creply,
                   pc, step, last, awaiting, rbPending, outcome>>

\* A crashed server restarts: as primary if the control plane still names it,
\* otherwise as a replica (demoted).
Restart(s) ==
    /\ role[s] = "down"
    /\ role' = [role EXCEPT ![s] = IF s = cp THEN "primary" ELSE "replica"]
    /\ UNCHANGED <<cp, log, history, crashes, conn, inflight, sresp, ptx, pinned,
                   override, told, suspect, parked, parkedFrom, preq, creply, pc,
                   step, last, awaiting, rbPending, outcome>>

-----------------------------------------------------------------------------

\* The client has run its program; the system may stop here. Any other state
\* with no step enabled is a real deadlock, and TLC reports it.
Done ==
    /\ pc > Len(Program)
    /\ ~awaiting
    /\ UNCHANGED vars

Next ==
    \/ Done
    \/ ClientSend \/ ClientRecv
    \/ AnswerAborted \/ AnswerDead \/ Forward \/ Replay \/ ProxyRecv \/ ProxyDeath
    \/ (HoldTimeout /\ HoldTimeoutRest)
    \/ Probe \/ LearnOverride \/ RetireOld \/ TcpUserTimeout
    \/ ServerProcess
    \/ \E s \in Servers : Crash(s) \/ Promote(s) \/ Replicate(s) \/ Restart(s)

Spec == Init /\ [][Next]_vars

\* The proxy, the servers and the client keep taking the steps open to them;
\* crashes, promotions and restarts are the environment and need no fairness.
ProxyStep ==
    \/ AnswerAborted \/ AnswerDead \/ Forward \/ Replay \/ ProxyRecv \/ ProxyDeath
    \/ (HoldTimeout /\ HoldTimeoutRest) \/ Probe \/ LearnOverride \/ RetireOld
    \/ TcpUserTimeout

FairSpec ==
    /\ Spec
    /\ WF_vars(ClientSend) /\ WF_vars(ClientRecv)
    /\ WF_vars(ProxyStep) /\ WF_vars(ServerProcess)

-----------------------------------------------------------------------------
(* What must hold *)

TypeOK ==
    /\ role \in [Servers -> {"primary", "replica", "down"}]
    /\ cp \in Servers
    /\ conn \in Conn \cup {NoConn}
    /\ inflight \in Req \cup {NoReq}
    /\ sresp \in {None, "ok", "refused", "rb"}
    /\ ptx \in {"idle", "intx", "aborted", "dead"}
    /\ override \in Servers \cup {None}
    /\ parked \in Req \cup {NoReq}
    /\ preq \in Req \cup {NoReq}
    /\ creply \in ClientReplies \cup {None}
    /\ outcome \in [Txns -> {None, "ok", "rolledback", "unknown"}]

Committed == {history[i] : i \in 1..Len(history)}
EverWritten == UNION Committed

\* A transaction the client was told rolled back left no write anywhere.
HonestRollback ==
    \A t \in Txns : outcome[t] = "rolledback" => Writes(t) \cap EverWritten = {}

\* A transaction the client was told committed was committed, whole.
HonestCommit ==
    \A t \in Txns : outcome[t] = "ok" => Writes(t) \in Committed

\* No server ever commits part of a client transaction.
Atomic ==
    \A i \in 1..Len(history) : \E t \in Txns : history[i] = Writes(t)

\* Nothing is committed twice: no replay duplicated a write.
NoDuplicate ==
    \A i, j \in 1..Len(history) : i /= j => history[i] /= history[j]

\* The proxy only ever connects to the grant's primary or to a server the
\* control plane named.
RoutesOnlyWhereTold ==
    conn /= NoConn => conn.srv \in {GrantPrimary} \cup told

\* Every client request is answered: no hold, park or drain waits forever.
Terminates == <>(pc > Len(Program))

Safety == HonestRollback /\ HonestCommit /\ Atomic /\ NoDuplicate /\ RoutesOnlyWhereTold

=============================================================================
