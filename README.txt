Lume for Windows
================

Lume needs Windows 11 (64-bit). It uses Microsoft Edge WebView2, which comes
with Windows 11.

Unzip the whole Lume folder before you start. Keep lume.exe, lume-mcp.exe and
lume-agent.exe together in the same folder, then open lume.exe. If you move
lume.exe alone or run it from inside the zip, it will not work.

Lume is not signed yet, so Windows may show a warning such as "Windows
protected your PC". Click "More info", then "Run anyway". Only download Lume
from the project's own releases.

Lume saves its data in %APPDATA%\lume (usually
C:\Users\<your name>\AppData\Roaming\lume). That folder holds settings,
history, bookmarks, downloads list, tabs, chats and the audit log. Lume also
keeps the browser cache, cookies and temporary bridge files in
%LOCALAPPDATA%\lume (usually C:\Users\<your name>\AppData\Local\lume).
Downloads are saved in your Downloads folder by default. API keys are kept in
Windows Credential Manager, not in the Lume folder.

To remove Lume, close it, delete the unzipped Lume folder, and delete the
%APPDATA%\lume and %LOCALAPPDATA%\lume folders. You can also remove saved API
keys from Windows Credential Manager.


Lume para Windows
=================

O Lume precisa do Windows 11 (64 bits). Ele usa o Microsoft Edge WebView2,
que já vem com o Windows 11.

Descompacte a pasta Lume inteira antes de abrir. Mantenha lume.exe,
lume-mcp.exe e lume-agent.exe juntos na mesma pasta e abra lume.exe. Se você
mover lume.exe sozinho ou abrir de dentro do zip, o Lume não funciona.

O Lume ainda não tem assinatura digital, então o Windows pode mostrar um
aviso como "O Windows protegeu seu PC". Clique em "Mais informações" e depois
em "Executar assim mesmo". Baixe o Lume apenas dos lançamentos do próprio
projeto.

O Lume guarda os dados em %APPDATA%\lume (normalmente
C:\Users\<seu nome>\AppData\Roaming\lume). Essa pasta tem as configurações, o
histórico, os favoritos, a lista de downloads, as abas, as conversas e o
registro de atividades. O Lume também guarda o cache do navegador, os cookies
e arquivos temporários da ponte em %LOCALAPPDATA%\lume (normalmente
C:\Users\<seu nome>\AppData\Local\lume). Os arquivos baixados vão para a
pasta Downloads por padrão. As chaves de API ficam no Gerenciador de
Credenciais do Windows, não na pasta do Lume.

Para remover o Lume, feche o programa, apague a pasta Lume que você
descompactou e apague as pastas %APPDATA%\lume e %LOCALAPPDATA%\lume. Você
também pode remover as chaves de API salvas no Gerenciador de Credenciais do
Windows.
