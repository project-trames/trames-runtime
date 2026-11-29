from pathlib import Path
import hashlib,json,re,statistics,subprocess,sys,time
r=Path(__file__).resolve().parent
io=r.parent
old=io/'packed-code-20261129'
fixture=io/'host-cost-20261129'
def run(label, args):
    out=subprocess.run(args,text=True,capture_output=True,timeout=600)
    (r/(label+'.json')).write_text(out.stdout)
    (r/(label+'.log')).write_text(out.stderr)
    assert out.returncode == 0,(label,out.stdout,out.stderr)
    print('completed',label,flush=True)
    return json.loads(out.stdout)
if sys.argv[1]=='app':
    lanes=[('native-before',['python3',str(fixture/'native-gzip.py')]),
        ('baseline',['taskset','-c','2',str(old/'host-app-jit')]),
        ('candidate',['taskset','-c','2',str(r/'host-app-jit')]),
        ('candidate-repeat',['taskset','-c','2',str(r/'host-app-jit')]),
        ('baseline-repeat',['taskset','-c','2',str(old/'host-app-jit')]),
        ('native-after',['python3',str(fixture/'native-gzip.py')])]
    cases={1:{},4:{}}
    for label,args in lanes:
        if label.startswith(('baseline','candidate')):
            args += [str(fixture/'fixture.tar.gz'),'e3e403c21642bfa76d9ab746e6e729f3b9c80c332168ea12367f37b83d69db91']
        d=run('gzip-'+label,args)
        if isinstance(d,list): rows=d
        else:
            parts=re.split(r'CASE-(1|4)\r\n',d['transcript']); assert len(parts)==5
            rows=[]
            for i in [1,3]:
                copies=int(parts[i]);s=parts[i+1]
                timers=[json.loads(x) for x in re.findall(r'\{"elapsed_ns":\d+,"wait_status":\d+\}',s)]
                assert len(timers)==4 and all(x['wait_status']==0 for x in timers)
                rows.append({'copies':copies,'output_bytes':int(re.search(r'\s+(\d+) /tmp/host-cost.gz',s).group(1)),'output_sha256':re.search(r'([0-9a-f]{64})\s+/tmp/host-cost.gz',s).group(1),'samples_ns':[x['elapsed_ns'] for x in timers]})
        for row in rows: cases[row['copies']][label]=row
    summary=[]
    for copies,lanes in cases.items():
        assert len({(x['output_bytes'],x['output_sha256']) for x in lanes.values()})==1
        med={family:statistics.median(sum([lanes[x]['samples_ns'][1:] for x in labels],[])) for family,labels in {'native':['native-before','native-after'],'baseline':['baseline','baseline-repeat'],'candidate':['candidate','candidate-repeat']}.items()}
        summary.append({'copies':copies,'input_bytes':919304*copies,'medians_ns':med,'candidate_over_native':med['candidate']/med['native'],'baseline_over_native':med['baseline']/med['native'],'elapsed_reduction':1-med['candidate']/med['baseline'],'output_bytes':next(iter(lanes.values()))['output_bytes'],'output_sha256':next(iter(lanes.values()))['output_sha256'],'lanes':lanes})
    (r/'gzip-summary.json').write_text(json.dumps(summary,indent=2)+'\n')
    for row in summary: print('gzip',row['copies'],row['medians_ns'],'ratio',round(row['candidate_over_native'],3),'reduction',round(row['elapsed_reduction']*100,2),flush=True)
else:
    records=[]
    for cycle,order in enumerate([['native','baseline','candidate'],['candidate','baseline','native']]*4):
        for position,label in enumerate(order):
            exe=(old if label=='baseline' else r)/'host-cost-micro'
            lane='native' if label=='native' else 'jit'
            start=time.time_ns()
            out=subprocess.check_output(['taskset','-c','2',str(exe),lane],text=True,timeout=600)
            rows=[json.loads(x) for x in out.splitlines()]
            assert len(rows)==(4 if lane=='native' else 16)
            records.append({'cycle':cycle,'position':position,'label':label,'start_unix_ns':start,'end_unix_ns':time.time_ns(),'rows':rows})
            (r/'micro-progress.json').write_text(json.dumps({'completed':len(records),'total':24,'last':label}))
            print('micro',len(records),'of 24',label,flush=True)
    (r/'micro.json').write_text(json.dumps({'cycles':8,'samples_per_cell':5,'warmup_ms':250,'virtual_cpu':2,'records':records},indent=2)+'\n')
    cells={}
    for process in records:
        for row in process['rows']: cells.setdefault((process['label'],row['backend'],row['mode'],row['workload']),[]).append(row['median_ns'])
    agg=[{'label':label,'backend':b,'mode':m,'workload':w,'median_ns':statistics.median(v),'process_medians_ns':v} for (label,b,m,w),v in cells.items()]
    (r/'micro-summary.json').write_text(json.dumps(agg,indent=2)+'\n')
    (r/'micro-candidate-check.json').write_text(json.dumps({'records':[{**x,'backend':'native' if x['label']=='native' else 'jit'} for x in records if x['label']!='baseline']},indent=2)+'\n')
