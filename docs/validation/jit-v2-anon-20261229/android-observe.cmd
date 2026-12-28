echo MEMCHECK
while read k v u;do case "$k" in MemTotal:|MemAvailable:|MemFree:|CommitLimit:|Committed_AS:) echo $k $v;; esac;done </proc/meminfo
while read l;do echo PRESSURE "$l";done </proc/pressure/memory
echo END_MEM
echo boot=$(getprop sys.boot_completed) anim=$(getprop init.svc.bootanim) mult=$(getprop ro.hw_timeout_multiplier)
echo RSS_BEGIN
ps -A -o PID,PPID,RSS,NAME
echo RSS_END
if [ "$(getprop sys.boot_completed)" = 1 ]; then
dumpsys -t 10 activity activities |grep -E 'topResumedActivity|mCurrentFocus|mFocusedApp'|head -4
fi
echo UI_END
