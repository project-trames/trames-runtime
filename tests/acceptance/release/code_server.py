# SPDX-License-Identifier: GPL-3.0-or-later
"""Real code-server workspace, file watcher and PTY command through Firefox UI."""
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import socket
import subprocess
import sys
import time
import urllib.parse
import urllib.request


def run(request, directory, session, emit, stop, deadline):
    architecture=os.uname().machine
    choices=[shutil.which('code-server'),'/opt/trames-release-qa/code-server-npm/node_modules/.bin/code-server',
             '/opt/trames-release-qa/code-server-4.141.0-linux-'+('arm64' if architecture=='aarch64' else 'amd64')+'/bin/code-server']
    executable=next((p for p in choices if p and Path(p).is_file()),None)
    if not executable:return dict(status='blocked',reason='fixed code-server fixture required',assertions={})
    headless = request.get('driver') == 'code-server-headless'
    # The desktop fixture is disposable. Keep the headless test's unique
    # workspace on the persistent root for an independent post-boot read.
    parent = Path('/root') if headless else directory
    project=parent/('TramesQA:'+request['token']);project.mkdir(mode=0o700)
    initial='input-'+request['token']+'.txt'
    (project/initial).write_text('Trames QA workspace\n')
    userdata=directory/'user-data';(userdata/'User').mkdir(parents=True)
    (userdata/'User/settings.json').write_text(json.dumps({'workbench.startupEditor':'none','update.mode':'none','extensions.autoUpdate':False}))
    config=directory/'config.yaml';config.write_text('auth: none\ncert: false\n')
    with socket.socket() as p:p.bind(('127.0.0.1',0));port=p.getsockname()[1]
    environment=dict(os.environ,HOME=str(directory))
    node=Path('/opt/trames-release-qa/node24/bin')
    if (node/'node').is_file():environment['PATH']=str(node)+':'+environment.get('PATH','')
    server=None
    logs=[]
    stages={}
    def stage(label):
        stages[label]=time.monotonic()-(deadline-request['timeout'])
        (directory/'stage.log').write_text(json.dumps(stages,indent=2))
    def wait(predicate,label):
        stage(label)
        end = min(deadline - 5, time.monotonic() + 45) if headless else deadline
        while time.monotonic()<end:
            if server.poll() is not None:raise RuntimeError('code-server exited before '+label)
            try:
                value=predicate()
                if value:return value
            except (TimeoutError, ValueError):
                # A timed-out Marionette frame cannot be resumed by sending
                # another command. Preserve the failing operation and reply.
                if label != 'code-server health':
                    raise
            except OSError:pass
            time.sleep(.2)
        raise TimeoutError(label)

    def check_workspace(client):
        def value(reply):
            return reply['value'] if isinstance(reply,dict) and set(reply)=={'value'} else reply
        def execute(script):return value(client.command('WebDriver:ExecuteScript',{'script':script,'args':[],'newSandbox':False,'sandbox':'default'}))
        def trust_owned_workspace():
            return execute('if(location.origin!=='+json.dumps(url.rstrip('/'))+'||new URL(location.href).searchParams.get("folder")!=='+json.dumps(str(project))+')return false;for(const b of document.querySelectorAll(".monaco-dialog-box button,.monaco-dialog-box [role=button],.monaco-dialog-box .monaco-button")){if(b.getClientRects().length&&["Yes, I trust the authors","Trust Folder & Continue"].includes(b.textContent.trim())){b.click();return true}} return false;')
        def element(selector):
            reply=value(client.command('WebDriver:FindElement',{'using':'css selector','value':selector}))
            return next(v for k,v in reply.items() if k.startswith('element-'))
        try:
            wait(lambda:execute('return location.origin==='+json.dumps(url.rstrip('/'))+' && new URL(location.href).searchParams.get("folder")==='+json.dumps(str(project))+' && !!document.querySelector(".monaco-workbench")'),'real Monaco workbench')
            # Accept trust only for this newly generated, owned QA workspace.
            def directory_ready():
                if trust_owned_workspace():
                    return False
                return execute('return document.body.innerText.includes('+json.dumps(initial)+')')
            wait(directory_ready,'opened workspace directory')
            watched='watch-'+request['token']+'.txt';(project/watched).write_text('file watcher mutation\n')
            wait(lambda:execute('return document.body.innerText.includes('+json.dumps(watched)+')'),'real file watcher update')
            if headless:
                # Use browser input events for the edit and Save command.
                # Read back through Linux, independently of Monaco's model.
                def keys(*parts):
                    actions = []
                    for part in parts:
                        actions.extend(dict(type='keyDown', value=c) for c in part)
                        actions.extend(dict(type='keyUp', value=c) for c in reversed(part))
                    client.command('WebDriver:PerformActions', {'actions': [
                        {'type': 'key', 'id': 'qa-keyboard', 'actions': actions}]})
                stage('open file')
                row = element('.explorer-viewlet .monaco-list-row[aria-label="' + initial + '"]')
                client.command('WebDriver:ElementClick', {'id': row})
                def editor_ready():
                    if trust_owned_workspace():
                        return False
                    return execute('return [...document.querySelectorAll(".monaco-editor .view-line")].some(l=>l.innerText.replaceAll("\\u00a0"," ").includes("Trames QA workspace"))')
                wait(editor_ready, 'editor rendered')
                line = element('.editor-instance .monaco-editor .view-line')
                client.command('WebDriver:ElementClick', {'id': line})
                wait(lambda:execute('return !!document.activeElement.closest(".monaco-editor")'), 'editor focused')
                keys('\ue009a', *request['token'], '\ue009s')
                wait(lambda:(project/initial).read_text() == request['token'], 'editor saved')
            actions=[{'type':'keyDown','value':'\ue009'},{'type':'keyDown','value':'\ue008'},{'type':'keyDown','value':'`'},
                     {'type':'keyUp','value':'`'},{'type':'keyUp','value':'\ue008'},{'type':'keyUp','value':'\ue009'}]
            client.command('WebDriver:PerformActions',{'actions':[{'type':'key','id':'qa-keyboard','actions':actions}]})
            # The terminal input can exist before the asynchronous trust dialog.
            # Wait for the actual PTY-backed terminal, handling only this QA folder.
            def terminal_ready():
                if trust_owned_workspace():
                    return False
                return execute('const d=document.querySelector(".monaco-dialog-modal-block.dimmed");return (!d || !d.getClientRects().length || getComputedStyle(d).visibility==="hidden") && !document.body.innerText.includes("Restricted Mode is intended") && !!document.querySelector(".xterm-helper-textarea") && !!document.querySelector(".xterm-rows, .xterm-screen canvas")')
            wait(terminal_ready,'terminal ready after workspace trust')
            terminal=element('.xterm-helper-textarea');client.command('WebDriver:ElementClick',{'id':terminal})
            sentinel=directory/'terminal-ok'
            command='printf '+shlex.quote(request['token'])+' > '+shlex.quote(str(sentinel))+'; exit\n'
            client.command('WebDriver:ElementSendKeys',{'id':terminal,'text':command})
            wait(lambda:sentinel.is_file() and sentinel.read_text()==request['token'],'terminal command completed in guest')
            if headless:
                return dict(status='completed', assertions=dict(workbench=True, directory=True,
                            file_watch=True, terminal=True, editor_saved=True, native_capture=False),
                            stage_seconds=stages)
            execute('const c=document.createElement("canvas");c.width=400;c.height=240;c.style="position:fixed;left:50%;top:50%;transform:translate(-50%,-50%);z-index:2147483647";document.body.append(c);const x=c.getContext("2d");x.fillStyle="rgb(22,163,74)";x.fillRect(0,0,400,240);x.fillStyle="rgb(213,57,169)";x.fillRect(0,0,100,120);x.fillStyle="rgb(38,139,210)";x.fillRect(300,120,100,120);return true;')
            stage('native workspace capture')
            emit('READY',dict(token=request['token'],kind='code-server'))
            assert select.select([sys.stdin],[],[],max(0,min(30,deadline-time.monotonic())))[0],'missing native workspace capture receipt'
            assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
            return dict(status='completed',assertions=dict(workbench=True,directory=True,file_watch=True,terminal=True),
                        stage_seconds=stages)
        except BaseException:
            try:
                if headless:
                    (directory/'workbench-focus.log').write_text(str(execute('return [document.activeElement.outerHTML.slice(0,400), [...document.querySelectorAll(".monaco-editor")].map(x=>x.className)]')))
                (directory/'workbench-dom.log').write_text(str(execute('return document.body.innerText'))[-131072:])
            except Exception:pass
            # Do not request a host screenshot if the guest can no longer wait
            # for its acknowledgement. A late write masks the actual timeout.
            if headless or deadline-time.monotonic()<30:
                raise
            emit('READY',dict(token=request['token'],kind='diagnostic'))
            if select.select([sys.stdin],[],[],max(0, min(30, deadline-time.monotonic())))[0]:sys.stdin.readline()
            raise

    try:
        for name in ['code-server.stdout.log','code-server.stderr.log']:
            logs.append((directory/name).open('wb'))
        server=subprocess.Popen([executable,'--config',str(config),'--bind-addr','127.0.0.1:'+str(port),'--auth','none',
                                 '--user-data-dir',str(userdata),'--extensions-dir',str(directory/'extensions'),
                                 '--disable-telemetry','--disable-update-check',str(project)],env=environment,
                                stdout=logs[0],stderr=logs[1],start_new_session=True)
        url='http://127.0.0.1:%d/'%port
        def health():
            with urllib.request.urlopen(url+'healthz',timeout=2) as response:return response.status==200
        wait(health,'code-server health')
        # Browser startup and server health share the same budget. Keep
        # the backend available while the workbench saves state on unload.
        target=url+'?folder='+urllib.parse.quote(str(project))
        result=session(target, check_workspace)
        if result['status']=='completed':
            os.killpg(server.pid,15)
            server.wait(timeout=max(0,min(15,deadline-time.monotonic())))
            result['server_exit']=server.returncode
        return result
    finally:
        stop(server)
        for stream in logs:stream.close()
