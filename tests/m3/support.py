"""Owned Rust CLI/Core fixtures. SQLite reads are independent behavioral witnesses."""
import contextlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import time
from unittest.mock import patch

ROOT=Path(__file__).resolve().parents[2]
BINARY=Path(os.environ.get("CREW_TEST_BINARY",ROOT/"target/debug/crew")).resolve()


def cli(state,*args,input=None,env=None,ok=True,json_output=True,timeout=40):
    environment={**os.environ,"CREW_STATE":str(state),"CREW_EXECUTABLE":str(BINARY),
                 "CREW_ADAPTER_ROOT":str(ROOT),**(env or {})}
    result=subprocess.run([str(BINARY),*map(str,args)],input=input,capture_output=True,text=True,
                          env=environment,timeout=timeout)
    if ok and result.returncode:
        raise AssertionError(f"crew {args[:2]} failed {result.returncode}: {result.stderr} {result.stdout[:300]}")
    if not ok:return result
    return json.loads(result.stdout) if json_output else result.stdout


class Resident:
    def __init__(self,state,*,adapter_root=ROOT,automation=None,environment=None,sessions=None,units=None,native=None):
        self.state=Path(state).resolve()
        self.root=Path(adapter_root).resolve()
        self.automation=automation
        self.extra_env=environment or {}
        self.sessions=sessions or []
        self.units=units or []
        self.native=native
        self.process=None
        self.patch=None

    def __enter__(self):
        signal.signal(signal.SIGCHLD,signal.SIG_DFL)
        self.state.mkdir(parents=True,exist_ok=True,mode=0o700)
        self.state.chmod(0o700)
        self.env={"CREW_STATE":str(self.state),"CREW_EXECUTABLE":str(BINARY),
                  "CREW_ADAPTER_ROOT":str(self.root),"CREW_NAME":"fixture",**self.extra_env}
        self.patch=patch.dict(os.environ,self.env)
        self.patch.start()
        self.config=self.state/"fixture-core.json"
        value={"version":1,"sessions":[str(path) for path in self.sessions],"units":self.units}
        if self.native is not None:value["native"]=self.native
        if self.automation is not None:value["automation"]=self.automation
        self.config.write_text(json.dumps(value))
        self.config.chmod(0o600)
        self.log=(self.state/"fixture-core.log").open("a")
        try:
            self.start()
        except BaseException:
            self.stop()
            self.log.close()
            self.patch.stop()
            raise
        return self

    def start(self):
        self.process=subprocess.Popen([str(BINARY),"core","--config",str(self.config)],
            env={**os.environ,**self.env},stdin=subprocess.DEVNULL,stdout=self.log,stderr=self.log)
        deadline=time.monotonic()+(60 if self.native is not None else 10)
        while time.monotonic()<deadline:
            if self.process.poll() is not None:
                raise AssertionError((self.state/"fixture-core.log").read_text()[-3000:])
            result=cli(self.state,"status",env=self.env,ok=False,timeout=2)
            if result.returncode==0:return
            time.sleep(.02)
        raise AssertionError("owned Core did not start")

    def stop(self):
        if self.process is not None:
            self.process.terminate()
            try:self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill();self.process.wait(timeout=5)
            self.process=None

    def __exit__(self,*_):
        self.stop()
        self.log.close()
        self.patch.stop()

    @contextlib.contextmanager
    def stopped(self):
        self.stop()
        try:yield self
        finally:self.start()

    def run(self,*args,**kwargs):
        return cli(self.state,*args,env=self.env,**kwargs)

    def callback(self,operation,payload=None):
        return self.run("_callback",operation,input=json.dumps(payload) if payload is not None else None)

    def sql(self,statement,params=(),*,write=False):
        mode="rw" if write else "ro"
        with sqlite3.connect(f"file:{self.state}/crew.db?mode={mode}",uri=True,timeout=10) as connection:
            return connection.execute(statement,params).fetchall()

    def meta(self,key,default=None):
        rows=self.sql("SELECT value FROM meta WHERE key=?",(key,))
        return json.loads(rows[0][0]) if rows else default

    def seed_meta(self,key,value):
        self.sql("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                 (key,json.dumps(value)),write=True)

    def seed_streams(self,rows):
        with self.stopped():
            self.sql("DELETE FROM streams",write=True)
            for name,row in rows.items():
                self.sql("INSERT INTO streams(name,row) VALUES(?,?)",(name,json.dumps(row)),write=True)
                self.sql("INSERT INTO principals(name,kind,state) VALUES(?,'stream',?) ON CONFLICT(name) DO UPDATE SET state=excluded.state",
                         ("chatgpt:"+name,row.get("state","working")),write=True)

    def streams(self):
        return {name:json.loads(row) for name,row in self.sql("SELECT name,row FROM streams")}

    def mail(self,to="lead"):
        return [json.loads(row) for row, in self.sql("SELECT row FROM mail WHERE recipient=? ORDER BY rowid",(to,))]

    def due(self,ids=None,seconds_ago=1):
        from datetime import datetime,timezone
        due=datetime.fromtimestamp(time.time()-seconds_ago,timezone.utc).isoformat()
        with self.stopped():
            for identity,raw in self.sql("SELECT id,row FROM tasks WHERE id GLOB 'timer:*'"):
                if ids is not None and identity not in ids:continue
                row=json.loads(raw);row["due_at"]=due
                self.sql("UPDATE tasks SET row=? WHERE id=?",(json.dumps(row),identity),write=True)
                self.sql("UPDATE timers SET row=? WHERE task_id=?",(json.dumps(row),identity),write=True)
        return due

    def wait(self,predicate,seconds=5):
        deadline=time.monotonic()+seconds
        while time.monotonic()<deadline:
            value=predicate()
            if value:return value
            time.sleep(.02)
        raise AssertionError("owned condition not observed")
