@echo off
chcp 936 >nul 2>&1
setlocal EnableExtensions

title fxxkyunyundong
set "APP_NAME=fxxkyunyundong"
set "PYVER=3.11.9"
set "HERE=%~dp0"

rem 定位项目目录：支持脚本与源码同级，或脚本位于项目文件夹上一级
set "ROOT="
if exist "%HERE%fxxkyunyundong.py" set "ROOT=%HERE%"
if not defined ROOT if exist "%HERE%fxxkyunyundong\fxxkyunyundong.py" set "ROOT=%HERE%fxxkyunyundong"
if not defined ROOT goto :no_project
if "%ROOT:~-1%"=="\" if not "%ROOT:~-2%"==":\" set "ROOT=%ROOT:~0,-1%"

pushd "%ROOT%" >nul 2>&1
if errorlevel 1 goto :no_project
set "ROOT=%CD%"

set "FORCE_DEPS=0"
set "NO_GUI=0"

:parse_args
if "%~1"=="" goto :args_done
if /i "%~1"=="deps" set "FORCE_DEPS=1"
if /i "%~1"=="nogui" set "NO_GUI=1"
shift
goto :parse_args

:args_done
set "VENV=%ROOT%\.venv"
set "PY=%VENV%\Scripts\python.exe"
set "PYW=%VENV%\Scripts\pythonw.exe"
set "LOCAL_PY=%ROOT%\python-%PYVER%\python.exe"
set "WORK=%ROOT%\.tmp"
set "REQ=%ROOT%\requirements.txt"

echo ================================================
echo   fxxkyunyundong 一键运行
echo ================================================
echo.

call :ensure_ready
if errorlevel 1 goto :failed

if "%NO_GUI%"=="1" (
    echo [完成] 运行环境已就绪。
    goto :success
)

echo [启动] 正在打开 fxxkyunyundong ...
set "PYTHONUTF8=1"
if exist "%PYW%" (
    start "" "%PYW%" "%ROOT%\%APP_NAME%.py"
) else (
    start "" "%PY%" "%ROOT%\%APP_NAME%.py"
)
goto :success

rem ---------- 环境准备 ----------

:ensure_ready
if not exist "%PY%" goto :fresh_env
if "%FORCE_DEPS%"=="1" goto :install_deps
call :verify_deps
if errorlevel 1 goto :install_deps
echo [就绪] 现有运行环境已通过校验。
exit /b 0

:fresh_env
echo [1/3] 准备 Python 运行环境...
set "PYEXE="
if exist "%LOCAL_PY%" set "PYEXE=%LOCAL_PY%"
if defined PYEXE goto :make_env
call :find_python
if defined PYEXE goto :make_env
call :download_python
if not defined PYEXE goto :err_python

:make_env
if exist "%VENV%" rmdir /s /q "%VENV%" >nul 2>&1
echo       创建虚拟环境 .venv ...
"%PYEXE%" -m venv "%VENV%" >nul 2>&1
if not exist "%PY%" goto :err_venv

:install_deps
echo [2/3] 准备依赖...
if not exist "%PY%" goto :err_venv
call :ensure_pip
if errorlevel 1 goto :err_venv
call :pip_install
if errorlevel 1 goto :err_deps
call :verify_deps
if errorlevel 1 goto :err_deps
echo [3/3] 运行环境校验通过。
exit /b 0

:verify_deps
"%PY%" -c "import PyQt6.QtWebEngineWidgets, pydantic, gmssl, geographiclib, requests" >nul 2>&1
exit /b %errorlevel%

:ensure_pip
"%PY%" -m pip --version >nul 2>&1
if not errorlevel 1 exit /b 0
echo       修复 pip ...
"%PY%" -m ensurepip --upgrade --default-pip >nul 2>&1
"%PY%" -m pip --version >nul 2>&1
if errorlevel 1 exit /b 1
exit /b 0

:pip_install
call :pip_try "https://pypi.tuna.tsinghua.edu.cn/simple/"
if not errorlevel 1 exit /b 0
call :pip_try "https://mirrors.aliyun.com/pypi/simple/"
if not errorlevel 1 exit /b 0
call :pip_try "https://pypi.org/simple/"
if not errorlevel 1 exit /b 0
exit /b 1

:pip_try
echo       尝试源：%~1
"%PY%" -m pip install --disable-pip-version-check --no-warn-script-location -i "%~1" -r "%REQ%"
if errorlevel 1 exit /b 1
exit /b 0

:find_python
call :probe py -3
call :probe py -3.13
call :probe py -3.12
call :probe py -3.11
call :probe py -3.10
call :probe python
exit /b 0

:probe
if defined PYEXE exit /b 0
for /f "delims=" %%P in ('%* -c "import sys;print(sys.executable)" 2^>nul') do call :accept_python "%%~P"
exit /b 0

:accept_python
if defined PYEXE exit /b 0
if not exist "%~1" exit /b 0
"%~1" -c "import sys;sys.exit(0 if sys.version_info[:2]>=(3,10) and 'conda' not in sys.version.lower() and 'conda' not in sys.prefix.lower() else 1)" >nul 2>&1
if errorlevel 1 exit /b 0
set "PYEXE=%~1"
exit /b 0

:download_python
echo       未找到可用的官方 Python，正在下载 Python %PYVER% ...
if not exist "%WORK%" mkdir "%WORK%"
set "SETUP=%WORK%\python-%PYVER%-amd64.exe"
set "PY_URL1=https://mirrors.huaweicloud.com/python/%PYVER%/python-%PYVER%-amd64.exe"
set "PY_URL2=https://www.python.org/ftp/python/%PYVER%/python-%PYVER%-amd64.exe"
call :download "%PY_URL1%" "%SETUP%"
if not exist "%SETUP%" call :download "%PY_URL2%" "%SETUP%"
if not exist "%SETUP%" exit /b 1
echo       静默安装到项目目录 python-%PYVER% ...
start /wait "" "%SETUP%" /quiet InstallAllUsers=0 PrependPath=0 Include_launcher=0 Include_test=0 Include_doc=0 Include_dev=0 AssociateFiles=0 Shortcuts=0 TargetDir="%ROOT%\python-%PYVER%"
del /q "%SETUP%" >nul 2>&1
if exist "%LOCAL_PY%" set "PYEXE=%LOCAL_PY%"
exit /b 0

:download
if exist "%~2" del /q "%~2" >nul 2>&1
where curl >nul 2>&1
if not errorlevel 1 (
    curl -L --fail --retry 2 --connect-timeout 15 -o "%~2" "%~1" >nul 2>&1
    if exist "%~2" exit /b 0
)
where bitsadmin >nul 2>&1
if not errorlevel 1 (
    bitsadmin /transfer fxxkyunyundong /priority foreground "%~1" "%~2" >nul 2>&1
    if exist "%~2" exit /b 0
)
powershell -NoProfile -ExecutionPolicy Bypass -Command "try { Invoke-WebRequest -UseBasicParsing -Uri '%~1' -OutFile '%~2' } catch { exit 1 }" >nul 2>&1
if exist "%~2" exit /b 0
exit /b 1

rem ---------- 错误处理与退出 ----------

:err_python
echo.
echo [错误] 没有找到可用的 Python，自动下载也未成功。
echo        请安装 python.org 的 Python 3.10+（勾选 Add python.exe to PATH）后重试。
echo        如果使用 Anaconda/Miniconda，请改用官方 Python。
goto :failed

:err_venv
echo.
echo [错误] 无法创建或修复虚拟环境 .venv。
echo        请删除项目目录下的 .venv 后重试，并确认磁盘可写。
goto :failed

:err_deps
echo.
echo [错误] 依赖安装或加载失败。
echo        请检查网络后重试，或删除 .venv 再运行一次。
goto :failed

:no_project
echo.
echo [错误] 找不到 fxxkyunyundong.py。
echo        请把本脚本放在项目根目录，或放在 fxxkyunyundong 文件夹的上一级。
pause
endlocal
exit /b 1

:failed
echo.
echo 启动已中止。请根据上面的提示处理后重试。
pause
popd >nul 2>&1
endlocal
exit /b 1

:success
popd >nul 2>&1
endlocal
exit /b 0
