"""Exact wait4 CPU and peak-RSS accounting for one owned helper process tree."""
import json
import os
import signal
import subprocess
import time


def measured(command, log, output, timeout=900, stdout=None, cwd=None):
    started=time.perf_counter()
    process=subprocess.Popen(command,stdout=stdout or log,stderr=log,cwd=cwd,start_new_session=True)
    while True:
        pid,status,usage=os.wait4(process.pid,os.WNOHANG)
        if pid:break
        if time.perf_counter()-started>timeout:
            try:os.killpg(process.pid,signal.SIGKILL)
            except ProcessLookupError:pass
            _,status,usage=os.wait4(process.pid,0)
            break
        time.sleep(.02)
    process.returncode=os.waitstatus_to_exitcode(status)
    output.write_text(json.dumps(dict(command=command,wall_seconds=time.perf_counter()-started,
        user_seconds=usage.ru_utime,system_seconds=usage.ru_stime,peak_rss_bytes=usage.ru_maxrss*1024,
        voluntary_context_switches=usage.ru_nvcsw,involuntary_context_switches=usage.ru_nivcsw,
        exit_code=process.returncode,scope='Complete helper lifetime, including reaped subprocess CPU. Peak RSS is the largest individual process high-water mark, not summed tree memory.'),indent=2)+'\n')
    if process.returncode:raise subprocess.CalledProcessError(process.returncode,command)
