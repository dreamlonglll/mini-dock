"""磁盘占用。最小的插件示例，说明见 docs/plugins.md。"""

import json
import os
import shutil
import sys
import time

# 设置窗口用 --options 来问有哪些选项，答完就退出。没有选项的插件不用管这个参数
if "--options" in sys.argv:
    drives = [d for d in "CDEFGH" if os.path.exists(d + ":\\")]
    choices = [{"value": d, "label": d + " 盘"} for d in drives]
    print(json.dumps([{"key": "drive", "label": "磁盘", "choices": choices}]))
    sys.exit()

# 用户选了什么。没选过的不在里面，要自己给默认值
options = json.loads(os.environ.get("MINI_DOCK_OPTIONS", "{}"))
drive = options.get("drive", "C")

while True:
    total, used, _ = shutil.disk_usage(drive + ":\\")
    level = used / total
    print(json.dumps({"top": drive + " 盘", "bottom": f"{level:.0%}", "level": level}))
    time.sleep(5)
