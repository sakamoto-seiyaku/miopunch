#!/usr/bin/env python3
"""Native file references across two existing POSIX hosts; SSH carries control only."""
import argparse
import json
from pathlib import Path
import shlex
import subprocess
import sys
import threading
import time

from check_native_client import Host


def remote(alias, code):
    return subprocess.check_output(
        ['ssh', '-T', '-oBatchMode=yes', alias, 'python3 -c ' + shlex.quote(code)], text=True)


def write_json(alias, path, value):
    remote(alias, f'from pathlib import Path; Path({path!r}).write_text({json.dumps(value)!r})')


def resources(alias, directory, names):
    code = f'''import json,pathlib
out={{}}
for name in {names!r}:
 try:
  pid=int(pathlib.Path({directory!r},name+'.pid').read_text())
  raw=pathlib.Path('/proc',str(pid),'stat').read_text()
  fields=raw[raw.rindex(')')+2:].split()
  status=pathlib.Path('/proc',str(pid),'status').read_text().splitlines()
  out[name]={{'cpu_ticks':int(fields[11])+int(fields[12]),'rss_kib':int(next(s for s in status if s.startswith('VmRSS:')).split()[1])}}
 except (OSError,StopIteration): pass
print(json.dumps(out))'''
    return json.loads(remote(alias, code))


class Runner:
    def __init__(self, args):
        self.args, self.output = args, args.output.resolve()
        self.output.mkdir(parents=True, exist_ok=False)
        self.sequence, self.hosts = 0, []
        self.transcript = self.output / 'measurements.jsonl'
        self.record_lock = threading.Lock()

    def record(self, label, operation, value):
        # Host requests contain only paths/identities; invitation bytes stay remote.
        row = dict(at=time.time(), label=label, event=operation, result=value)
        with self.record_lock:
            with self.transcript.open('a') as stream:
                stream.write(json.dumps(row) + '\n')
        if operation in {'transfer', 'environment'}:
            print(json.dumps(row), flush=True)

    def host(self, name, alias, directory, mode, action, invitation=None, configuration=None):
        node = f'{directory}/{mode}/{name}'
        args = [action, node] + ([invitation] if invitation else [])
        if configuration:
            args.append(configuration)
        binary = directory + '/miopunch-client'
        code = (f'import os,pathlib; pathlib.Path({directory!r},{name!r}+".pid").write_text(str(os.getpid())); '
                f'os.environ["RUST_MIN_STACK"]="8388608"; os.execv({binary!r},{[binary,*args]!r})')
        return Host(self, mode + '-' + name, alias, action, node,
                    invitation=invitation, configuration=configuration,
                    command=['ssh', '-T', '-oBatchMode=yes', alias, 'python3 -c ' + shlex.quote(code)])

    def transfer(self, mode, sender, receiver, c, sender_host, receiver_host, name):
        size = self.args.file_bytes
        source = sender.directory + '/' + name + '.bin'
        remote(sender_host, f'''from pathlib import Path
size={size}
with Path({source!r}).open('wb') as f:
 for offset in range(0,size,65536):
  f.write(bytes(((offset+i)*31+17)%251 for i in range(min(65536,size-offset))))''')
        before = sender.call('ping', address=receiver.address)
        receive_before = receiver.call('ping', address=sender.address)
        if mode == 'mid1':
            for status in [before, receive_before]:
                paths = status['transport']['paths']
                assert any(p['selected'] and p['remote'].get('Custom', {}).get('id') == 0x6d696f646174 for p in paths), status
        outer_before = [c.call('ping', address=n.address) for n in [sender, receiver]] if sender is not c and receiver is not c else None
        started = time.monotonic()
        task = sender.call('file_send', address=receiver.address, path=source)['task']
        stop = threading.Event()
        pings = []

        def ping_loop():
            while not stop.is_set():
                began = time.monotonic()
                try:
                    response = sender.call('ping', address=receiver.address)
                    pings.append(dict(elapsed=time.monotonic()-started, total=time.monotonic()-began, response=response))
                except Exception as error:
                    pings.append(dict(elapsed=time.monotonic()-started, error=str(error)))
                stop.wait(0.2)

        worker = threading.Thread(target=ping_loop)
        worker.start()
        samples, previous, last_progress, last_resource = [], -1, started, started-2
        final = None
        try:
            while time.monotonic()-started < 300:
                current = next((t for t in receiver.call('files_status')['tasks'] if t['id'] == task), None)
                now = time.monotonic()
                if current:
                    if current['state'] == 'awaiting_approval':
                        receiver.call('file_approve', task=task)
                    if current['bytes'] > previous:
                        previous, last_progress = current['bytes'], now
                    sample = dict(elapsed=now-started, bytes=current['bytes'], state=current['state'], quiet=now-last_progress)
                    if now-last_resource >= 1:
                        sample['resources'] = {self.args.a_host: resources(self.args.a_host,self.args.a_directory,['A','C']),
                                               self.args.b_host: resources(self.args.b_host,self.args.b_directory,['B'])}
                        last_resource = now
                    samples.append(sample)
                    if current['state'] == 'complete':
                        final = current
                        break
                    assert current['state'] not in {'failed','cancelled'}, current
                time.sleep(0.05)
            elapsed = time.monotonic()-started
            assert final is not None, '300 second file completion watchdog'
        finally:
            stop.set()
            worker.join(timeout=90)
            assert not worker.is_alive(), 'finite product Ping must settle'
        # Independent receiver-side disk read, after stopping the throughput clock.
        result = remote(receiver_host, f'''import pathlib,json
size={size};offset=0
with pathlib.Path({final['local_path']!r}).open('rb') as f:
 while data:=f.read(65536):
  assert data==bytes(((offset+i)*31+17)%251 for i in range(len(data)))
  offset+=len(data)
assert offset==size
print(json.dumps({{'verified':True,'bytes':offset}}))''')
        after = sender.call('ping', address=receiver.address)
        receive_after = receiver.call('ping', address=sender.address)
        assert before['transport']['connection'] == after['transport']['connection']
        assert receive_before['transport']['connection'] == receive_after['transport']['connection']
        outer_after = [c.call('ping',address=n.address) for n in [sender,receiver]] if outer_before else None
        if outer_before:
            for first,last in zip(outer_before,outer_after):
                assert first['transport']['connection']==last['transport']['connection']
        self.record(mode, 'transfer', dict(name=name, bytes=size, seconds=elapsed, mib_per_second=size/1048576/elapsed,
            file_verified=json.loads(result)['verified'],thresholds_evaluated=False,interaction_summary=dict(ping_successes=sum('response'in p for p in pings),ping_errors=sum('error'in p for p in pings)), before=before, after=after, receive_before=receive_before, receive_after=receive_after,
            outer_before=outer_before, outer_after=outer_after, samples=samples,pings=pings))

    def close_group(self, group, primary_error):
        errors=[]
        for node in reversed(group):
            try:node.stop()
            except Exception as error:
                errors.append(str(error))
                self.record(node.label,'cleanup_error',dict(error=str(error)))
        if errors and not primary_error:
            raise RuntimeError('owned host cleanup failed: '+ '; '.join(errors))

    def run_outer(self):
        a_host,b_host=self.args.a_host,self.args.b_host
        a_dir,b_dir=self.args.a_directory,self.args.b_directory
        group=[]
        try:
            c=self.host('C',a_host,a_dir,'direct','open');group.append(c)
            a=self.host('A',a_host,a_dir,'direct','open');group.append(a)
            b=self.host('B',b_host,b_dir,'direct','open');group.append(b)
            for node in [a,b,c]:node.call('files_enable',directory=node.directory+'/inbox')
            for node in [a,b]:node.call('ping',address=c.address);c.call('service_sync',address=node.address)
            for node in [a,b]:node.call('service_sync',address=c.address)
            for sender,receiver,source_host,target_host,name in [
                (a,c,a_host,a_host,'outer-a-c'),(c,a,a_host,a_host,'outer-c-a'),
                (b,c,b_host,a_host,'outer-b-c'),(c,b,a_host,b_host,'outer-c-b')]:
                self.transfer('outer',sender,receiver,c,source_host,target_host,name)
        finally:
            self.close_group(group,sys.exc_info()[0] is not None)

    def run(self):
        if self.args.outer_only:
            self.run_outer()
            return
        a_host,b_host = self.args.a_host,self.args.b_host
        a_dir,b_dir = self.args.a_directory,self.args.b_directory
        ports_a=json.loads(remote(a_host,f'import socket,json; s=[socket.socket() for _ in range(2)]; [p.bind(({self.args.a_ip!r},0)) for p in s]; print(json.dumps([p.getsockname()[1] for p in s]))'))
        port_b=json.loads(remote(b_host,f'import socket,json; s=socket.socket(); s.bind(({self.args.b_ip!r},0)); print(json.dumps(s.getsockname()[1]))'))
        for alias in [a_host,b_host]:
            self.record(alias,'environment',json.loads(remote(alias,"import platform,pathlib,json,subprocess; print(json.dumps({'platform':platform.platform(),'cpu':next(s for s in pathlib.Path('/proc/cpuinfo').read_text().splitlines() if s.startswith('model name')),'interfaces':subprocess.check_output(['ip','-brief','addr'],text=True),'filesystem':subprocess.check_output(['df','-T','/tmp'],text=True)}))")))
        for mode in ['direct','mid1']:
            for alias,directory in [(a_host,a_dir),(b_host,b_dir)]:
                remote(alias,f'from pathlib import Path; Path({directory!r},{mode!r}).mkdir()')
            def config(ip,port,blocked=()):
                return dict(defaults=dict(revision=1,resources=[]),replacement=None,disabled=[],disabled_uses=[],
                    lan_discovery='Disabled',port_mapping='Disabled',udp_direct_disabled=True,tcp_direct_disabled=False,
                    member_data_relay_disabled=mode=='direct',tcp_listen=f'{ip}:{port}',disabled_tcp_addresses=list(blocked),
                    maintenance=dict(contact_timeout_ms=8000,exploration_interval_ms=60000))
            c_cfg=f'{a_dir}/{mode}/c.json';a_cfg=f'{a_dir}/{mode}/a.json';b_cfg=f'{b_dir}/{mode}/b.json'
            write_json(a_host,c_cfg,config(self.args.a_ip,ports_a[0]))
            write_json(a_host,a_cfg,config(self.args.a_ip,ports_a[1],[f'{self.args.b_ip}:{port_b}'] if mode=='mid1' else []))
            write_json(b_host,b_cfg,config(self.args.b_ip,port_b,[f'{self.args.a_ip}:{ports_a[1]}'] if mode=='mid1' else []))
            group=[]
            try:
                c=self.host('C',a_host,a_dir,mode,'create',configuration=c_cfg);group.append(c)
                c.call('export_recovery_card',path=f'{a_dir}/{mode}/card');c.call('acknowledge_recovery_saved')
                inv_a=f'{a_dir}/{mode}/a.inv';inv_b=f'{a_dir}/{mode}/b.inv'
                c.call('issue_precode',path=inv_a,seconds=600,max_uses=1)
                a=self.host('A',a_host,a_dir,mode,'join',invitation=inv_a,configuration=a_cfg);group.append(a)
                assert a.call('request',path=inv_a)['stage']=='Complete'
                c.call('issue_precode',path=inv_b,seconds=600,max_uses=1)
                remote_inv=f'{b_dir}/{mode}/b.inv'
                subprocess.run(['scp','-q','-3',f'{a_host}:{inv_b}',f'{b_host}:{remote_inv}'],check=True)
                b=self.host('B',b_host,b_dir,mode,'join',invitation=remote_inv,configuration=b_cfg);group.append(b)
                assert b.call('request',path=remote_inv)['stage']=='Complete'
                for node in [a,b,c]:node.call('files_enable',directory=node.directory+'/inbox')
                for node in [a,b]:c.call('ping',address=node.address);c.call('service_sync',address=node.address)
                for node in [a,b]:node.call('service_sync',address=c.address)
                # The Hyper-V guest can initiate toward the routed host. Warm
                # that same direct session once, then reuse it in both directions.
                if mode=='direct':b.call('ping',address=a.address)
                for repetition in range(3 if mode=='direct' else 1):
                    self.transfer(mode,a,b,c,a_host,b_host,f'a-b-{repetition}')
                    self.transfer(mode,b,a,c,b_host,a_host,f'b-a-{repetition}')
            finally:
                self.close_group(group,sys.exc_info()[0] is not None)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for prefix in ['a','b']:
        parser.add_argument(f'--{prefix}-host',required=True)
        parser.add_argument(f'--{prefix}-directory',required=True)
        parser.add_argument(f'--{prefix}-ip',required=True)
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--file-bytes',type=int,default=64*1024*1024)
    parser.add_argument('--outer-only',action='store_true')
    Runner(parser.parse_args()).run()

if __name__=='__main__':main()
