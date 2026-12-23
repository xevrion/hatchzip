# The two flaky tests over and over, with the suite as the load.
set -u
export HATCHZIP_EXPECT_PUNCH=1
bin() { ls -t target/debug/deps/$1-* | grep -v '\.' | head -1; }
raw=$PWD/$(bin raw); large=$PWD/$(bin large_files_plan); core=$PWD/$(bin hatchzip_core)
tally() { echo "$1: $(grep -c '^test result: ok. 1 passed' $2) passed, $(grep -c '^test result: FAILED' $2) failed"; }
if [ "$PART" = off ]; then
  export PROBE_OFF=1
  for i in 1 2 3; do "$large" --exact a_kept_tar_gz_finishes_on_exactly_the_planned_space 2>&1 | grep -E "test result|requires|more is"; done
  exit 0
fi
"$core" --exact platform::macos::tests::a_slowly_written_file_keeps_nothing_past_its_end --nocapture 2>&1 | grep -E "left alone|test result"
end=$((SECONDS + 600))
(while [ $SECONDS -lt $end ]; do cargo nextest run -p hatchzip --locked --features rar --no-fail-fast -E 'not binary(large_files_plan)' 2>&1 | grep -E "Summary|FAIL \[" ; done >load.log) &
load=$!
loop() { while [ $SECONDS -lt $end ]; do "$1" --exact "$2" >>$3 2>&1; echo >>$3; done; }
loop "$raw" sparse_image_resumes_without_backing_old_holes sparse.log &
a=$!
loop "$raw" sparse_image_resumes_in_a_zero_run zero.log &
b=$!
loop "$core" platform::macos::tests::a_slowly_written_file_keeps_nothing_past_its_end unit.log &
c=$!
loop "$large" a_kept_tar_gz_finishes_on_exactly_the_planned_space large.log
wait $a $b $c
kill $load 2>/dev/null
tally "kept tar.gz" large.log; tally "sparse resume" sparse.log; tally "sparse zero run" zero.log; tally "unit" unit.log
grep -h "finished in" large.log | sed 's/.*finished in//' | tr '\n' ' '; echo
grep -hE "requires|more is|bytes allocated|panicked" large.log sparse.log zero.log unit.log | sort | uniq -c | head -20
cat load.log | sort | uniq -c | head
