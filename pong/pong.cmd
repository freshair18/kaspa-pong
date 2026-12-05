@echo off
setlocal
pushd "%~dp0" || exit /b 1
REM Cargo returns immediately when the executable is already current, but rebuilds
REM it after a source update. Do not silently launch a stale binary after git pull.
cargo build --locked -p kaspa-pong --bin pong --target-dir target
if errorlevel 1 (
  popd
  exit /b 1
)
"target\debug\pong.exe" %*
set "PONG_EXIT=%ERRORLEVEL%"
popd
exit /b %PONG_EXIT%
