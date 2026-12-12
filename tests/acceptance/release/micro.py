# SPDX-License-Identifier: GPL-3.0-or-later
"""Fixed-work measurements; the first run records a baseline, never invents one."""
import hashlib,json,os,shutil,socket,subprocess,time
from pathlib import Path


def run(request,directory,*unused):
    tools={n:shutil.which(n) for n in ['sysbench','fio','iperf3']}
    if not all(tools.values()):return dict(status='blocked',reason='missing original microbenchmark tools',missing=[n for n,p in tools.items() if not p])
    metadata={n:dict(path=p,sha256=hashlib.sha256(Path(p).read_bytes()).hexdigest()) for n,p in tools.items()}
    def execute(name,argv,timeout=90):
        started=time.monotonic()
        p=subprocess.run(argv,cwd=directory,capture_output=True,timeout=timeout)
        (directory/(name+'.stdout.log')).write_bytes(p.stdout);(directory/(name+'.stderr.log')).write_bytes(p.stderr)
        (directory/(name+'.process.log')).write_text(json.dumps(dict(argv=argv,exit_code=p.returncode,seconds=time.monotonic()-started)))
        assert p.returncode==0,name+' failed ('+str(p.returncode)+'): '+p.stderr.decode(errors='replace')[-2000:]
        return p.stdout
    cores=os.cpu_count()
    cpu=execute('cpu',[tools['sysbench'],'cpu','--threads='+str(cores),'--cpu-max-prime=20000','--events=10000','--time=0','run'])
    assert b'total number of events:              10000' in cpu,cpu
    memory_mib=cores*128
    memory=execute('memory',[tools['sysbench'],'memory','--threads='+str(cores),'--memory-block-size=1M','--memory-total-size='+str(memory_mib)+'M','--time=0','run'])
    assert (str(memory_mib)+'.00 MiB transferred').encode() in memory,memory
    data=execute('fio',[tools['fio'],'--name=qa-fixed','--filename='+str(directory/'fio.bin'),'--size=64m','--io_size=32m','--rw=randrw','--rwmixread=70','--bs=4k','--ioengine=sync','--iodepth=1','--numjobs=1','--randseed=42','--randrepeat=1','--direct=0','--fsync_on_close=1','--unlink=1','--output-format=json'])
    fio=json.loads(data);assert len(fio['jobs'])==1 and fio['jobs'][0]['error']==0,fio
    job=fio['jobs'][0];assert job['read']['io_bytes']+job['write']['io_bytes']==32*1024*1024,job
    with socket.socket() as s:s.bind(('127.0.0.1',0));port=s.getsockname()[1]
    server=subprocess.Popen([tools['iperf3'],'-s','-1','-p',str(port),'-J'],stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
    try:
        # Wait for the listener without consuming its one accepted test connection.
        time.sleep(.5)
        data=execute('iperf3',[tools['iperf3'],'-c','127.0.0.1','-p',str(port),'-t','3','-P','4','-J'],30)
        network=json.loads(data);assert 'error' not in network and network['end']['sum_received']['bytes']>0,network
        server.wait(timeout=10)
        assert server.returncode==0
    finally:
        if server.poll() is None:
            os.killpg(server.pid,9);server.wait()
        stdout,stderr=server.communicate()
        (directory/'iperf3-server.stdout.log').write_bytes(stdout);(directory/'iperf3-server.stderr.log').write_bytes(stderr)
        (directory/'iperf3-server.process.log').write_text(json.dumps(dict(exit_code=server.returncode)))
    return dict(status='completed',assertions=dict(cpu_fixed_events=True,memory_fixed_bytes=True,fio_fixed_bytes=True,iperf3_loopback=True),resources=dict(cpus=cores),tools=metadata,measurements=dict(cpu_stdout=cpu.decode(),memory_stdout=memory.decode(),fio=job,iperf3=network['end']),scope='new fixed-work baseline; no historical regression verdict; iperf3 is guest loopback, host-to-guest HTTP/WebSocket is a separate suite')
