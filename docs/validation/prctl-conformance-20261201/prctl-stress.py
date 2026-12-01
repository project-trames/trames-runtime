from pathlib import Path
import subprocess,re,json,os,sys
r=Path('/Users/main/dev/trames');out=r/'target/prctl-conformance-20261201/final5';out.mkdir(exist_ok=True,parents=True)
cases=['process::compat::tests::complete_membarrier_abi_runs_on_sources_without_owner_or_mm_checkpoints','process::seccomp::tests::allowed_filtered_identity_calls_continue_on_workers_without_peer_checkpoints','process::seccomp::tests::unknown_entries_complete_on_sources_with_one_policy_decision_and_original_diagnostics','process::prctl_tests::common_prctl_controls_use_the_original_worker_task_and_saved_auxv','process::scheduling::tests::scheduling_subsystem_completes_on_sources_with_one_filter_decision_per_entry','process::seccomp::tests::policy_contention_releases_the_only_slot_and_resumes_after_epoch_cancellation']
cases += ['process::socket_wait_tests::all_blocked_related_accepts_are_adopted_without_an_interactive_service','process::socket_wait_tests::blocking_accept_returns_the_only_slot_for_a_connecting_peer_without_service','process::socket_wait_tests::filtered_unix_rights_resume_on_one_worker_after_owner_fd_reuse_without_rechecking_entry','process::vm::tests::vm_commit_quiesces_all_clone_vm_cpus_and_keeps_an_unrelated_vm_running']
cases += ['process::vm::tests::vm_commit_keeps_a_shared_readonly_library_peer_running']
records=[]
for host in (sys.argv[1:] or ['apple','linux']):
 log=Path('/private/tmp/prctl-conformance-'+host+'-final5.log').read_text()
 assert re.search(r'test result: ok\. 566 passed; 0 failed; 7 ignored;',log),host
 binary=re.findall(r'Running .*? \(([^)]+kernel_conformance[^)]+)\)',log)[0]
 for i in range(10):
  cmd=[binary,'--exact',*cases,'--test-threads=1']
  if host=='linux':cmd=['ssh','-F',str(r/'target/local-ci/lima/linux/ssh.config'),'lima-linux',' '.join(cmd)]
  else:cmd[0]=str(r/binary)
  name=f'{host}-{i}.log'
  with (out/name).open('w') as f:res=subprocess.run(cmd,stdout=f,stderr=subprocess.STDOUT,env=dict(os.environ,MVK_CONFIG_LOG_LEVEL='0'))
  text=(out/name).read_text();record=dict(host=host,iteration=i,exit=res.returncode,passed=bool(re.search(rf'test result: ok\. {len(cases)} passed; 0 failed;',text)));records.append(record)
  (out/('stress-'+host+'.json')).write_text(json.dumps(dict(cases=cases,runs=records),indent=2)+'\n')
  print(record,flush=True);assert record['exit']==0 and record['passed'],name
