#!/usr/bin/env python3
"""Exercise actual Native and Chromium file channels through the host operations."""
from pathlib import Path
import signal
import time

from check_file_results import ResultRunner, main


class ResumeRunner(ResultRunner):
    def complete_pair(self, sender, receiver, task, attempts):
        send = self.wait_task(sender, task)
        receive = self.wait_task(receiver, task)
        assert send['state'] == receive['state'] == 'complete', (send, receive)
        assert send['attempts'] == receive['attempts'] == attempts, (send, receive)
        assert send['id'] == receive['id'] == task
        assert send['receipt'] == receive['receipt'], (send, receive)
        assert send['transport']['channel_id'] == receive['transport']['channel_id']
        return send, receive

    def terminal(self, sender, receiver):
        receiver.call('terminal_enable', directory=self.path('parallel-terminal', False))
        address = dict(id=receiver.node, addrs=[])
        sender.call('service_sync', address=receiver.address)
        workspace = sender.call('terminal_create', address=address)['workspace']
        attachment = sender.call('terminal_attach', address=address, workspace=workspace)['id']
        return workspace, attachment, address

    def echo(self, sender, terminal, token):
        _, attachment, address = terminal
        command = f"printf 'MIO_%s\\n' '{token}'\r".encode()
        sender.call('terminal_send', address=address, attachment=attachment,
                    message=dict(type='bytes', data=list(command)))
        observed = b''
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            reply = sender.call('terminal_read', address=address, attachment=attachment)
            message = reply.get('message') or {}
            if message.get('type') == 'bytes':
                observed += bytes(message['data'])
            if f'MIO_{token}'.encode() in observed:
                self.record(sender.label, 'parallel_terminal_echo', dict(attachment=attachment, token=token))
                return
        raise AssertionError((terminal, token, observed))

    def native_partial(self, folder):
        partials = list(Path(folder).glob('.miopunch-*.partial'))
        assert len(partials) == 1, partials
        return partials[0]

    def native(self):
        receiver, sender = self.paired('resume-native')
        folder = self.enable(receiver, 'resume-native')
        sender.call('service_sync', address=receiver.address)
        terminal = self.terminal(sender, receiver)
        self.echo(sender, terminal, 'before_file')
        name = 'transparent.bin'
        size = 8 * 1024**2 + 19
        source, expected = self.generate(sender, name, size)
        receiver.call('file_cut_after', name=name, after=256 * 1024, permanent=False)
        task = self.send(sender, receiver, source)
        states = set()
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            a, b = self.task(sender, task), self.task(receiver, task)
            states.update(t['state'] for t in (a, b) if t)
            if a and a['state'] == 'complete':
                break
            assert 'paused' not in states and 'failed' not in states, (a, b)
            time.sleep(0.01)
        a, b = self.complete_pair(sender, receiver, task, 1)
        assert a['transport']['channel_carrier_replacements'] >= 1, a
        assert b['transport']['channel_carrier_replacements'] >= 1, b
        assert a['resumed_bytes'] == b['resumed_bytes'] == 0
        assert self.hash_file(b['local_path'], False) == expected
        self.record(receiver.label, 'transparent_original_file_channel', dict(states=sorted(states), sender=a, receiver=b))
        self.echo(sender, terminal, 'after_short_replacement')

        name = 'manual.bin'
        source, expected = self.generate(sender, name, size)
        receiver.call('file_cut_after', name=name, after=256 * 1024, permanent=True)
        start = time.monotonic()
        task = self.send(sender, receiver, source)
        a = self.wait_task(sender, task, terminal=False, state='paused')
        b = self.wait_task(receiver, task, terminal=False, state='paused')
        assert time.monotonic() - start >= 58, (a, b)
        partial = self.native_partial(folder)
        saved = partial.stat().st_size
        assert 0 < saved == b['bytes'] < a['bytes'] <= size, (a, b, saved)
        assert partial.read_bytes() == Path(source).read_bytes()[:saved]
        assert not (Path(folder) / name).exists()
        self.echo(sender, terminal, 'while_file_paused')
        # Lose reachability without restarting or replacing either node. The
        # old file task must stay paused even when the real peer replies again.
        receiver.process.send_signal(signal.SIGSTOP)
        try:
            sender.call('ping', address=receiver.address, ok=False)
        finally:
            receiver.process.send_signal(signal.SIGCONT)
        assert receiver.process.poll() is None
        assert sender.call('ping', address=receiver.address)['reply'] == 'PONG'
        self.echo(sender, terminal, 'after_peer_returns')
        assert self.task(sender, task) == a and self.task(receiver, task) == b
        self.record(receiver.label, 'peer_became_reachable_without_resuming_file', dict(task=task, checkpoint=saved))
        assert partial.stat().st_size == saved

        wrong = Path(source).parent / 'wrong' / name
        wrong.parent.mkdir()
        wrong.write_bytes(b'W' * size)
        sender.call('file_continue', task=task, path=str(wrong))
        rejected = self.wait_task(sender, task, terminal=False, state='paused')
        assert rejected['error'] == 'integrity_mismatch' and rejected['attempts'] == 1, rejected
        assert self.task(receiver, task) == b
        self.echo(sender, terminal, 'before_manual_continuation')
        sender.call('file_continue', task=task)
        sent, received = self.complete_pair(sender, receiver, task, 2)
        assert sent['transport']['channel_id'] != a['transport']['channel_id']
        assert sent['resumed_bytes'] == received['resumed_bytes'] == saved
        assert self.hash_file(received['local_path'], False) == expected
        assert not partial.exists()
        self.echo(sender, terminal, 'after_manual_continuation')
        self.record(receiver.label, 'manual_new_channel_original_task', dict(sender=sent, receiver=received,
                    paused_sender_bytes=a['bytes'], saved_bytes=saved, content_mismatch_opened_no_stream=True))
        workspace, attachment, address = terminal
        sender.call('terminal_cancel', address=address, attachment=attachment)
        sender.call('terminal_end', address=address, workspace=workspace)

    def mixed_short(self, native, browser, folder):
        size = 8 * 1024**2 + 53
        for sender, receiver in [(browser, native), (native, browser)]:
            name = 'short-to-native.bin' if receiver == native else 'short-to-browser.bin'
            if sender == browser:
                source, expected = self.generate_browser(browser, name, size)
                native.call('file_cut_after', name=name, after=256 * 1024, permanent=False)
            else:
                source, expected = self.generate(native, name, size)
            task = self.send(sender, receiver, source)
            if sender == native:
                self.wait_live(native, browser, task)
                self.disconnect(native, task)
            states = set()
            deadline = time.monotonic() + 40
            while time.monotonic() < deadline:
                a, b = self.task(sender, task), self.task(receiver, task)
                states.update(t['state'] for t in (a, b) if t)
                assert 'paused' not in states and 'failed' not in states, (a, b)
                if a and a['state'] == 'complete':
                    break
                time.sleep(0.01)
            a, b = self.complete_pair(sender, receiver, task, 1)
            assert all(t['transport']['channel_carrier_replacements'] >= 1 and t['resumed_bytes'] == 0
                       for t in (a, b)), (a, b)
            if receiver == browser:
                assert self.browser.call(browser, 'file_hash', b['receipt']['saved_name'], False) == expected
            else:
                assert self.hash_file(b['local_path'], False) == expected
            self.record('mixed', 'transparent_original_file_channel', dict(sender=a, receiver=b, states=sorted(states)))

    def chromium(self):
        native = self.native_creator('resume-mixed-native')
        browser = self.browser_member(native, 'resume-mixed-browser')
        folder = self.enable(native, 'resume-mixed-native')
        self.browser.call(browser, 'enable_files')
        self.browser.call(browser, 'sync_services', native.node)
        native.call('service_sync', address=dict(id=self.browser_nodes[browser], addrs=[{'Relay':self.relay_url}]))
        self.mixed_short(native, browser, folder)
        name = 'to-native.bin'
        size = 12 * 1024**2 + 23
        source, expected_native = self.generate_browser(browser, name, size)
        native.call('file_cut_after', name=name, after=256 * 1024, permanent=True)
        to_native = self.send(browser, native, source)
        path, expected_browser = self.generate(native, 'to-browser.bin', size)
        to_browser = self.send(native, browser, path)
        self.wait_live(native, browser, to_browser)
        native.call('file_cut', task=to_browser)
        pauses = {}
        for sender, receiver, task in [(native, browser, to_browser), (browser, native, to_native)]:
            a = self.wait_task(sender, task, terminal=False, state='paused')
            b = self.wait_task(receiver, task, terminal=False, state='paused')
            stored = self.browser.call(browser, 'file_partial_size', task) if receiver == browser else self.native_partial(folder).stat().st_size
            assert 0 < stored == b['bytes'] < b['size'], (a, b, stored)
            pauses[task] = (a,b,stored)
        assert native.call('ping', address=dict(id=self.browser_nodes[browser], addrs=[{'Relay':self.relay_url}]))['reply'] == 'PONG'
        assert self.task(browser, to_native) == pauses[to_native][0]
        assert self.task(browser, to_browser) == pauses[to_browser][1]
        self.browser.call(browser, 'file_continue_source', to_native)
        # Stop one explicit attempt while OPFS is still opening the confirmed
        # half file, before the receiver can send this attempt's application Ready.
        self.browser.call(browser, 'file_hold_resume')
        try:
            native.call('file_continue', task=to_browser)
            deadline = time.monotonic() + 15
            while not self.browser.call(browser, 'file_resume_pending'):
                assert time.monotonic() < deadline
                time.sleep(0.01)
            waiting_ready = self.task(native, to_browser)
            assert waiting_ready['state'] == 'preparing' and waiting_ready['attempts'] == 2, waiting_ready
            native.call('file_cut', task=to_browser)
            # Keep the receiver's application request pending across the
            # deadline. A result lookup could not establish a saved outcome.
            paused_again = self.wait_task(native, to_browser, terminal=False, state='paused')
            assert paused_again['attempts'] == 2 and paused_again['receipt'] is None, paused_again
            assert self.task(browser, to_browser)['state'] == 'preparing'
        finally:
            self.browser.call(browser, 'file_release_resume')
        self.wait_task(browser, to_browser, terminal=False, state='paused')
        assert self.browser.call(browser, 'file_partial_size', to_browser) == pauses[to_browser][2]
        self.record('mixed', 'cut_before_resume_ready_preserves_task', dict(task=to_browser, attempts=2))
        native.call('file_continue', task=to_browser)
        for sender, receiver, task in [(native, browser, to_browser), (browser, native, to_native)]:
            before, _, stored = pauses[task]
            a, b = self.complete_pair(sender, receiver, task, 3 if receiver == browser else 2)
            assert a['transport']['channel_id'] != before['transport']['channel_id']
            assert a['resumed_bytes'] == b['resumed_bytes'] == stored
            if receiver == browser:
                assert self.browser.call(browser, 'file_hash', b['receipt']['saved_name'], False) == expected_browser
            else:
                assert self.hash_file(b['local_path'], False) == expected_native
            self.record('mixed', 'original_task_continues_from_storage', dict(sender=a, receiver=b,
                        actual_saved_offset=stored, browser_receiver=receiver == browser))


if __name__ == '__main__':
    main(ResumeRunner, 'file-resume')
