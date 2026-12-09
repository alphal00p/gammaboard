"""Private benchmark lifecycle with time for a database shutdown checkpoint."""
import json
import time

from benchmarks import common


class Session(common.Session):
    def db_command(self, command):
        try:
            return super().db_command(command)
        except RuntimeError as error:
            if command != 'stop' or str(error) != 'service process shutdown not confirmed':
                raise
            started=time.monotonic()
            receipt=self.directory/'control/status.json'
            while time.monotonic()-started < 40:
                if receipt.exists() and json.loads(receipt.read_text()).get('state') == 'stopped':
                    common.write_json(self.output/'delayed-shutdown.json',dict(
                        reason='PostgreSQL shutdown checkpoint exceeded initial 20-second wait',
                        additional_seconds=time.monotonic()-started))
                    return
                time.sleep(.1)
            raise
