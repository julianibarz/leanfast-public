leanrt archive: rc-p7-once-nat-kc5-reclaim8 = reclaim5's libleanrt source (8d3a05f) + reclaim8 (branch reclaim8 aa0e2c6):
refs variant libleanrt.a 937acd6b, with reclaim7's libleancpp pair (plain 82935cdd, native 519b88d7: interpreter cancel).
reclaim8: a reclaim keeps its tag's residue charged to the tag (lr_alloc_tag_residue(tag), u64::MAX for all) instead of
folding it into OTHER, adds lr_alloc_tag_reclaim2 figures and LR_ALLOC_RECLAIM_CENSUS=1, and the sweep frees the
deletion-list links of threads stopped mid-free (LR_ALLOC_RECLAIM_LINKS=0 / LR_ALLOC_RESIDUE=0 turn them off). MT blocks
are still kept. Runtime notes: README.runtime.txt. Copied from /mnt/project-files/runtime-design/bin/rc-p7-once-nat-kc5-reclaim8.
  LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=$PWD/libleanrt.a LF_LEANCPP_ARCHIVE=$PWD/libleancpp.a linux/build-server.sh
(keep the file name libleancpp.a: lean_text.ld matches it by name).
