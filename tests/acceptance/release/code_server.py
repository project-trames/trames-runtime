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


def run(request, directory, Marionette, emit, stop, browser_environment):
    architecture=os.uname().machine
    choices=[shutil.which('code-server'),'/opt/trames-release-qa/code-server-npm/node_modules/.bin/code-server',
             '/opt/trames-release-qa/code-server-4.141.0-linux-'+('arm64' if architecture=='aarch64' else 'amd64')+'/bin/code-server']
    executable=next((p for p in choices if p and Path(p).is_file()),None)
    firefox=shutil.which('firefox') or shutil.which('firefox-esr')
    if not executable or not firefox:return dict(status='blocked',reason='fixed code-server and Firefox fixture required')
    project=directory/('TramesQA:'+request['token']);project.mkdir()
    initial='input-'+request['token']+'.txt'
    (project/initial).write_text('Trames QA workspace\n')
    userdata=directory/'user-data';(userdata/'User').mkdir(parents=True)
    (userdata/'User/settings.json').write_text(json.dumps({'workbench.startupEditor':'none','update.mode':'none','extensions.autoUpdate':False}))
    config=directory/'config.yaml';config.write_text('auth: none\ncert: false\n')
    with socket.socket() as p:p.bind(('127.0.0.1',0));port=p.getsockname()[1]
    with socket.socket() as p:p.bind(('127.0.0.1',0));marionette_port=p.getsockname()[1]
    profile=directory/'firefox-profile';profile.mkdir()
    (profile/'user.js').write_text('user_pref("marionette.port", %d);\n'%marionette_port)
    environment=dict(os.environ,HOME=str(directory))
    node=Path('/opt/trames-release-qa/node24/bin')
    if (node/'node').is_file():environment['PATH']=str(node)+':'+environment.get('PATH','')
    server=browser=None;client=None
    logs=[]
    deadline=time.monotonic()+request['timeout']
    def wait(predicate,label):
        (directory/'stage.log').write_text(label+'\n')
        while time.monotonic()<deadline:
            if server.poll() is not None:raise RuntimeError('code-server exited before '+label)
            try:
                value=predicate()
                if value:return value
            except (OSError,ValueError):pass
            time.sleep(.2)
        raise TimeoutError(label)
    def value(reply):
        return reply['value'] if isinstance(reply,dict) and set(reply)=={'value'} else reply
    def execute(script):return value(client.command('WebDriver:ExecuteScript',{'script':script,'args':[],'newSandbox':False,'sandbox':'default'}))
    def trust_owned_workspace():
        return execute('for(const b of document.querySelectorAll("button,[role=button],.monaco-button")){if(["Yes, I trust the authors","Trust Folder & Continue"].includes(b.textContent.trim())){b.click();return true}} return false;')
    def element(selector):
        reply=value(client.command('WebDriver:FindElement',{'using':'css selector','value':selector}))
        return next(v for k,v in reply.items() if k.startswith('element-'))
    try:
        for name in ['code-server.stdout.log','code-server.stderr.log','code-firefox.stdout.log','code-firefox.stderr.log']:
            logs.append((directory/name).open('wb'))
        server=subprocess.Popen([executable,'--config',str(config),'--bind-addr','127.0.0.1:'+str(port),'--auth','none',
                                 '--user-data-dir',str(userdata),'--extensions-dir',str(directory/'extensions'),
                                 '--disable-telemetry','--disable-update-check',str(project)],env=environment,
                                stdout=logs[0],stderr=logs[1],start_new_session=True)
        url='http://127.0.0.1:%d/'%port
        def health():
            with urllib.request.urlopen(url+'healthz',timeout=2) as response:return response.status==200
        wait(health,'code-server health')
        browser=subprocess.Popen([firefox,'--no-remote','--profile',str(profile),'--marionette',url+'?folder='+urllib.parse.quote(str(project))],
                                 env=browser_environment(directory),stdout=logs[2],stderr=logs[3],start_new_session=True)
        client=wait(lambda:Marionette(marionette_port),'Firefox Marionette connection')
        client.command('WebDriver:NewSession',{})
        wait(lambda:execute('return !!document.querySelector(".monaco-workbench")'),'real Monaco workbench')
        # Accept trust only for this newly generated, owned QA workspace.
        trust_owned_workspace()
        wait(lambda:execute('return document.body.innerText.includes('+json.dumps(initial)+')'),'opened workspace directory')
        watched='watch-'+request['token']+'.txt';(project/watched).write_text('file watcher mutation\n')
        wait(lambda:execute('return document.body.innerText.includes('+json.dumps(watched)+')'),'real file watcher update')
        actions=[{'type':'keyDown','value':'\ue009'},{'type':'keyDown','value':'\ue008'},{'type':'keyDown','value':'`'},
                 {'type':'keyUp','value':'`'},{'type':'keyUp','value':'\ue008'},{'type':'keyUp','value':'\ue009'}]
        client.command('WebDriver:PerformActions',{'actions':[{'type':'key','id':'qa-keyboard','actions':actions}]})
        wait(lambda:execute('return !!document.querySelector(".xterm-helper-textarea")'),'real PTY terminal UI')
        trust_owned_workspace()
        wait(lambda:execute('const d=document.querySelector(".monaco-dialog-modal-block.dimmed");return !d || d.getClientRects().length===0 || getComputedStyle(d).visibility==="hidden"'),'workspace trust dialog completed')
        terminal=element('.xterm-helper-textarea');client.command('WebDriver:ElementClick',{'id':terminal})
        sentinel=directory/'terminal-ok'
        command='printf '+shlex.quote(request['token'])+' > '+shlex.quote(str(sentinel))+'; exit\n'
        client.command('WebDriver:ElementSendKeys',{'id':terminal,'text':command})
        wait(lambda:sentinel.is_file() and sentinel.read_text()==request['token'],'terminal command completed in guest')
        execute('const c=document.createElement("canvas");c.width=400;c.height=240;c.style="position:fixed;right:8px;bottom:8px;z-index:2147483647";document.body.append(c);const x=c.getContext("2d");x.fillStyle="rgb(22,163,74)";x.fillRect(0,0,400,240);x.fillStyle="rgb(213,57,169)";x.fillRect(0,0,100,120);x.fillStyle="rgb(38,139,210)";x.fillRect(300,120,100,120);return true;')
        emit('READY',dict(token=request['token'],kind='code-server'))
        assert select.select([sys.stdin],[],[],30)[0],'missing native workspace capture receipt'
        assert sys.stdin.readline().strip()=='CAPTURED:'+request['token']
        client.command('Marionette:Quit',{'flags':['eAttemptQuit']});client.socket.close();client=None
        browser_code=browser.wait(timeout=30)
        os.killpg(server.pid,15);server.wait(timeout=15)
        return dict(status='completed',assertions=dict(workbench=True,directory=True,file_watch=True,terminal=True,clean_exit=browser_code==0),
                    browser_exit=browser_code,server_exit=server.returncode)
    except BaseException:
        if client is not None:
            try:
                (directory/'workbench-dom.log').write_text(str(execute('return document.body.innerText'))[-131072:])
            except Exception:pass
        if browser is not None and browser.poll() is None:
            emit('READY',dict(token=request['token'],kind='diagnostic'))
            if select.select([sys.stdin],[],[],30)[0]:sys.stdin.readline()
        raise
    finally:
        if client is not None:client.socket.close()
        stop(browser);stop(server)
        for stream in logs:stream.close()
