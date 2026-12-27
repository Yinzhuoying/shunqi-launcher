!macro NSIS_HOOK_PREINSTALL
  ; 覆盖文件前先强制结束所有残留的瞬启进程（含改名副本与旧二进制名），杜绝文件被占用导致升级失败或回滚
  nsExec::Exec '"$SYSDIR\taskkill.exe" /F /T /IM 瞬启.exe'
  nsExec::Exec '"$SYSDIR\taskkill.exe" /F /T /IM shunqi-launcher.exe'
  Sleep 700
  ; 清理旧安装目录残留的 shunqi-launcher.exe 副本，避免同一目录同时有两个版本的可执行文件被误点启动
  Delete "$INSTDIR\shunqi-launcher.exe"
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec '"$SYSDIR\taskkill.exe" /F /T /IM 瞬启.exe'
  nsExec::Exec '"$SYSDIR\taskkill.exe" /F /T /IM shunqi-launcher.exe'
  Sleep 700
!macroend
