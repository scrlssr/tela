@echo off
rem Roda o diagnostico de memoria do tela (sem precisar mudar a politica de scripts do Windows).
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0tela-debug.ps1" %*
pause
