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
echo   鹤羽音形 (HEYU) · 一键导入双机加密同步包 (.heyu-sync)
echo   安全增量合并：绝不覆盖本机原有个人词库与习惯，导入后立即热生效
echo ======================================================================
echo.
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "Add-Type -AssemblyName System.Windows.Forms;" ^
  "$dlg = New-Object System.Windows.Forms.OpenFileDialog;" ^
  "$dlg.Title = '请选择鹤羽双机加密同步包 (.heyu-sync)';" ^
  "$dlg.Filter = '鹤羽加密同步包 (*.heyu-sync)|*.heyu-sync|所有文件 (*.*)|*.*';" ^
  "if ($dlg.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) { Write-Host '[已取消] 未选择文件。'; exit 0 }" ^
  "$inFile = $dlg.FileName;" ^
  "Write-Host ('已选择：' + $inFile) -ForegroundColor Cyan;" ^
  "$sec = Read-Host -AsSecureString '请输入该同步包的加密口令';" ^
  "$bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($sec);" ^
  "$pw = [Runtime.InteropServices.Marshal]::PtrToStringAuto($bstr);" ^
  "[Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr);" ^
  "$p = Start-Process -FilePath '%EXE%' -ArgumentList @('--import-sync', $inFile, '--passphrase', $pw) -Wait -PassThru -NoNewWindow;" ^
  "if ($p.ExitCode -eq 0) { Write-Host ''; Write-Host '[成功] 已安全增量合并个人词库、自学习记忆与语音热词，并已自动热重载生效！' -ForegroundColor Green } else { Write-Host '[失败] 同步口令错误或文件已损坏，未做任何修改。' -ForegroundColor Red }"
echo.
pause
