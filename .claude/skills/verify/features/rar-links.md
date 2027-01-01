# RAR 5 hard links and file copies

Run `hatchzip-ctl launch --features rar`, then `hatchzip-ctl drive rar-links` on a drive that supports hard links.

The driver writes a stored RAR 5 archive, checks that a copy pointing outside the output folder leaves the archive untouched, then writes a hard link and a file copy pointing to an earlier file. It stops extraction after both references are journaled and resumes the same command. Every output must match byte for byte. Only the hard link may share the target's file identity. The archive and progress files must be gone.
