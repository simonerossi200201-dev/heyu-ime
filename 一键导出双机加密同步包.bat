@echo off
chcp 65001 >nul
setlocal
set "DIR=%~dp0"
set "EXE=%DIR%heyu-ime.exe"
if not exist "%EXE%" (
    echo [错误] 找不到 heyu-ime.exe：%EXE%
    pause
    exit /b 1
)
echo ======================================================================
echo   鹤羽音形 (HEYU) · 一键导出双机加密同步包 (.heyu-sync)
echo   包含：个人词库 + 自学习词频/习惯/自造词记忆 + 语音热词表
echo   加密：PBKDF2-HMAC-SHA256 (120,000次) + 256位认证密文
echo ======================================================================
echo.
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$exe = '%EXE%';" ^
  "$desk = [Environment]::GetFolderPath('Desktop');" ^
  "$out = Join-Path $desk ('鹤羽双机加密同步包_' + (Get-Date -Format 'yyyyMMdd_HHmm') + '.heyu-sync');" ^
  "$sec = Read-Host -AsSecureString '请设置本次同步口令（至少 4 位，导入到另一台电脑时使用）';" ^
  "$bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($sec);" ^
  "$pw = [Runtime.InteropServices.Marshal]::PtrToStringAuto($bstr);" ^
  "[Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr);" ^
  "if ($pw.Length -lt 4) { Write-Host '[取消] 口令长度至少需要 4 位。' -ForegroundColor Red; exit 1 }" ^
  "$p = Start-Process -FilePath $exe -ArgumentList @('--export-sync', $out, '--passphrase', $pw) -Wait -PassThru -NoNewWindow;" ^
  "if ($p.ExitCode -eq 0 -and (Test-Path $out)) { Write-Host ''; Write-Host ('[成功] 已导出加密同步包到桌面：' + $out) -ForegroundColor Green; Write-Host '您可以将该文件拖入网盘或 U 盘，在另一台电脑双击【一键导入双机加密同步包.bat】即可无痛增量合并！' -ForegroundColor Cyan } else { Write-Host '[失败] 导出失败，请检查权限或重试。' -ForegroundColor Red }"
echo.
pause
