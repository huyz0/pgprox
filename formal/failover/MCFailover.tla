---------------------------- MODULE MCFailover ----------------------------
(* Finite instances of Failover for TLC. The .cfg files pick one and bind  *)
(* the switches.                                                           *)
EXTENDS Failover

MCServers == {"a", "b"}

\* Small: one transaction, then one autocommit write. Seconds.
MCProgram == <<"t1", "t2">>
MCKind == [t \in {"t1", "t2"} |-> IF t = "t1" THEN "tx" ELSE "auto"]

\* Large: a transaction, an autocommit write, another transaction, and a
\* third crash allowed. Minutes.
MCProgram3 == <<"t1", "t2", "t3">>
MCKind3 == [t \in {"t1", "t2", "t3"} |-> IF t = "t2" THEN "auto" ELSE "tx"]
=============================================================================
