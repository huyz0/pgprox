---------------------------- MODULE DeathTable ----------------------------
(* Prints the design's verdict table, one line per input, for the Rust     *)
(* conformance test. scripts/check-tla.sh runs this and compares the output *)
(* with death-table.txt; pgprox-session's failover tests read that file and *)
(* check the Rust decision against every line. The model checks the        *)
(* operators; this table carries them to the code unchanged.                *)
EXTENDS Failover, TLC

TableServers == {"a", "b"}
TableProgram == <<>>
TableKind == <<>>

Show(x) == IF x = None THEN "-" ELSE x

DeathLines ==
    {<<"death", p, IF pin THEN "pinned" ELSE "unpinned", Show(op),
       Show(DeathVerdict(p, pin, op).reply), DeathVerdict(p, pin, op).ptx>> :
        p \in {"idle", "intx"}, pin \in BOOLEAN,
        op \in {None, "begin", "write", "commit", "rollback"}}

HoldLines ==
    {<<"hold", p, "unpinned", op, HoldVerdict(p, op).reply, HoldVerdict(p, op).ptx>> :
        p \in {"idle"}, op \in {"begin", "write", "commit", "rollback"}}

ASSUME \A l \in DeathLines \cup HoldLines :
    PrintT(l[1] \o " " \o l[2] \o " " \o l[3] \o " " \o l[4] \o " -> "
           \o l[5] \o " " \o l[6])
=============================================================================
