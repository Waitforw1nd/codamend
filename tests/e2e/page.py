#!/usr/bin/python3
"""像网页那样和 `codamend open` 说话，验收脚本用它来点按钮。

page.py do 操作 [参数]   点一个按钮，等它做完，原样输出它说的话；没做成退出码 1，被拒绝退出码 2
page.py get 表达式       对盘点结果 `o` 求值，列表每行一项
page.py until 表达式     等到表达式成立输出 yes，等不到输出 no 和当时的状态
page.py raw 接口 [JSON]  直接发一个请求，输出状态码和回答；TOKEN 变量可以换掉令牌
"""

import functools
import json
import os
import sys
import time
import urllib.error
import urllib.request

HOME = os.environ.get("CODAMEND_HOME") or os.path.expanduser("~/.codamend")


@functools.cache
def where():
    """和网页一样，从头到尾只认打开时的那一个服务。"""
    with open(f"{HOME}/open.json") as f:
        return json.load(f)


def ask(what, body=None):
    at = where()
    token = os.environ.get("TOKEN", at["token"])
    url = f"http://127.0.0.1:{at['port']}/api/{what}"
    request = urllib.request.Request(url, json.dumps(body or {}).encode(), {"X-Token": token})
    try:
        with urllib.request.urlopen(request, timeout=60) as r:
            text = r.read()
            return r.status, json.loads(text) if text else None
    except urllib.error.HTTPError as e:
        return e.code, json.load(e)


def do(act, arg=""):
    code, answer = ask("do", {"act": act, "arg": arg})
    if code != 200:
        print(answer["error"])
        return 2
    rev, line = 0, 0
    while True:
        state = ask("state", {"rev": rev, "job": answer["job"], "line": line})[1]
        rev, job = state["rev"], state["job"]
        for text in job["lines"]:
            print(text)
        line += len(job["lines"])
        if job["done"] is not None:
            return 0 if job["done"] else 1


def look(text):
    data = ask("overview")[1]
    return eval(text, {"o": data, "os": os, "HOME": os.path.expanduser("~")}) if data else None


def until(text, limit=150):
    end = time.time() + limit
    while time.time() < end:
        try:
            if look(text):
                return "yes"
        except (KeyError, IndexError, StopIteration):
            pass
        time.sleep(0.3)
    state = ask("state")[1]
    return f"no：{state['stage'] or '已经做完'} {state['trouble']}"


def main():
    what, *rest = sys.argv[1:]
    if what == "do":
        sys.exit(do(*rest))
    if what == "get":
        out = look(rest[0])
        print(*(out if isinstance(out, list) else [out]), sep="\n")
    elif what == "until":
        print(until(rest[0]))
    elif what == "raw":
        code, answer = ask(rest[0], json.loads(rest[1]) if len(rest) > 1 else None)
        print(code, json.dumps(answer, ensure_ascii=False))


main()
