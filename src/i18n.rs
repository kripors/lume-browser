//! Interface language. English text is its own key; a Mac set to
//! Portuguese gets the table below, any other language gets English.
//! The chrome and panel pages receive the same table (`ui/i18n.js`).

use std::collections::HashMap;
use std::sync::OnceLock;

/// Set once by `init`. Unset (tests) means English.
static STRINGS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

/// Read the system language. Call once, before any window or menu.
pub fn init() {
    let table = if prefers_portuguese() { PT } else { &[] };
    let _ = STRINGS.set(table.iter().copied().collect());
}

fn prefers_portuguese() -> bool {
    #[cfg(target_os = "macos")]
    let language = objc2_foundation::NSLocale::preferredLanguages()
        .firstObject()
        .map(|l| l.to_string());
    #[cfg(windows)]
    let language = windows_preferred_ui_language();
    #[cfg(not(any(target_os = "macos", windows)))]
    let language = std::env::var("LANG").ok();
    language.is_some_and(|l| l.to_ascii_lowercase().starts_with("pt"))
}

#[cfg(windows)]
fn windows_preferred_ui_language() -> Option<String> {
    use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    use windows::core::PWSTR;

    let mut num_languages = 0u32;
    let mut buf_len = 0u32;
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut num_languages, None, &mut buf_len)
            .is_ok()
    };
    if !ok || buf_len == 0 {
        return None;
    }
    let mut buf = vec![0u16; buf_len as usize];
    let ok = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut num_languages,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut buf_len,
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// `text` in the interface language; text without a translation is kept.
pub fn tr(text: &str) -> &str {
    STRINGS.get().and_then(|s| s.get(text)).unwrap_or(&text)
}

/// `tr`, then each `{name}` replaced by its value.
pub fn trf(text: &str, values: &[(&str, &str)]) -> String {
    fill(tr(text), values)
}

/// One pass, so a value that itself contains `{name}` (a page title) is
/// never expanded.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find('}').map_or(rest.len(), |e| e + 1);
        let name = rest[..end].trim_matches(['{', '}']);
        match values.iter().find(|(n, _)| *n == name) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The script that translates the chrome and panel pages.
pub fn page_script() -> String {
    let strings = STRINGS.get().cloned().unwrap_or_default();
    let lang = if strings.is_empty() { "en" } else { "pt-BR" };
    let json = serde_json::to_string(&strings).unwrap_or_else(|_| "{}".into());
    let shortcut_pairs = if cfg!(windows) {
        crate::browser::shortcuts::windows_glyph_pairs()
    } else {
        Vec::new()
    };
    let shortcuts_json = serde_json::to_string(&shortcut_pairs).unwrap_or_else(|_| "[]".into());
    include_str!("../ui/i18n.js")
        .replace("__LUME_LANG__", lang)
        .replace(
            "__LUME_WINDOWS__",
            if cfg!(windows) { "true" } else { "false" },
        )
        .replace("__LUME_SHORTCUTS__", &shortcuts_json)
        .replace("__LUME_STRINGS__", &json)
}

const PT: &[(&str, &str)] = &[
    // Menus and shortcuts
    ("About Lume", "Sobre o Lume"),
    ("Quit Lume", "Encerrar o Lume"),
    (
        "Allow external agents to control tabs",
        "Permitir que agentes externos controlem abas",
    ),
    ("Edit", "Editar"),
    ("Undo", "Desfazer"),
    ("Redo", "Refazer"),
    ("Cut", "Recortar"),
    ("Copy", "Copiar"),
    ("Paste", "Colar"),
    ("Select All", "Selecionar Tudo"),
    ("View", "Visualizar"),
    ("Tabs on the side", "Abas na lateral"),
    ("Tabs on the side (⌘⇧L)", "Abas na lateral (⌘⇧L)"),
    ("Tabs on top", "Abas no topo"),
    ("Tabs on top (⌘⇧L)", "Abas no topo (⌘⇧L)"),
    ("Tabs", "Abas"),
    ("Tab {n}", "Aba {n}"),
    ("Tab 1–9", "Aba 1–9"),
    ("Help", "Ajuda"),
    ("Keyboard Shortcuts", "Atalhos de Teclado"),
    ("Close keyboard shortcuts", "Fechar atalhos de teclado"),
    ("New Tab", "Nova Aba"),
    ("Close Tab", "Fechar Aba"),
    ("Open Link in New Tab", "Abrir Link em Nova Aba"),
    (
        "Open Link in Private Window",
        "Abrir Link em Janela Privada",
    ),
    ("Open Image in New Tab", "Abrir Imagem em Nova Aba"),
    ("Open Video in New Tab", "Abrir Vídeo em Nova Aba"),
    ("Open Frame in New Tab", "Abrir Quadro em Nova Aba"),
    ("Address Bar", "Barra de Endereço"),
    ("Reload", "Recarregar"),
    ("Previous Tab", "Aba Anterior"),
    ("Next Tab", "Próxima Aba"),
    ("Zoom In", "Aumentar Zoom"),
    ("Zoom Out", "Diminuir Zoom"),
    ("Actual Size", "Tamanho Real"),
    ("New Private Window", "Nova Janela Privada"),
    ("Summarize This Page", "Resumir Esta Página"),
    ("Agent Chat", "Chat com o Agente"),
    // Toolbar and tabs
    ("Lume — Private", "Lume — Privada"),
    ("Private", "Privada"),
    (
        "External agent access on",
        "Acesso de agentes externos ligado",
    ),
    ("New tab", "Nova aba"),
    ("New tab (⌘T)", "Nova aba (⌘T)"),
    ("Close tab", "Fechar aba"),
    ("Agent tab: {title}", "Aba do agente: {title}"),
    ("Back", "Voltar"),
    ("Forward", "Avançar"),
    ("Stop", "Parar"),
    ("Secure connection", "Conexão segura"),
    ("Not secure", "Não seguro"),
    ("Search or enter address", "Pesquise ou digite um endereço"),
    ("Address and search bar", "Barra de endereço e pesquisa"),
    ("Suggestions", "Sugestões"),
    ("Switch to tab", "Ir para a aba"),
    ("Open tab", "Aba aberta"),
    ("Bookmark", "Favorito"),
    ("Reset zoom to actual size", "Voltar ao tamanho real"),
    ("Summarize this page", "Resumir esta página"),
    ("Summarize this page (⌘⇧S)", "Resumir esta página (⌘⇧S)"),
    ("Extensions", "Extensões"),
    (
        "Extensions are not available in a private window",
        "Extensões não funcionam em janela privada",
    ),
    ("Turn on {name}?", "Ligar {name}?"),
    (
        "{name} will be downloaded from the Chrome Web Store. It can read and change the pages you visit, like in Chrome. It does not work in private windows or in the agent's own tabs, and the agent cannot see it. Reload pages that are already open.",
        "{name} será baixada da Chrome Web Store. Ela pode ler e alterar as páginas que você visita, como no Chrome. Não funciona em janelas privadas nem nas abas do próprio agente, e o agente não a vê. Recarregue as páginas que já estão abertas.",
    ),
    ("Turn on", "Ligar"),
    ("Couldn't turn on {name}", "Não foi possível ligar {name}"),
    (
        "Extension pages are not shared with the agent",
        "Páginas de extensões não são compartilhadas com o agente",
    ),
    ("Ad blocker", "Bloqueador de anúncios"),
    (
        "Ad blocker: nothing to block here",
        "Bloqueador de anúncios: nada para bloquear aqui",
    ),
    (
        "Ad blocker on. Click to turn it off for this site.",
        "Bloqueador de anúncios ligado. Clique para desligar neste site.",
    ),
    (
        "Ad blocker off for this site. Click to turn it on.",
        "Bloqueador de anúncios desligado neste site. Clique para ligar.",
    ),
    ("Agent chat", "Chat com o agente"),
    ("Agent chat (⌘⇧A)", "Chat com o agente (⌘⇧A)"),
    ("Settings (⌘,)", "Configurações (⌘,)"),
    (
        "Agent chat: waiting for your answer",
        "Chat com o agente: esperando sua resposta",
    ),
    (
        "Agent chat: waiting for your answer (⌘⇧A)",
        "Chat com o agente: esperando sua resposta (⌘⇧A)",
    ),
    (
        "Agent chat is not available in a private window",
        "O chat com o agente não está disponível em janela privada",
    ),
    (
        "Summarize is not available in a private window",
        "O resumo não está disponível em janela privada",
    ),
    (
        "Wait for the current reply to finish",
        "Espere a resposta atual terminar",
    ),
    (
        "Nothing to summarize on a new tab",
        "Não há o que resumir em uma nova aba",
    ),
    (
        "Wait for the page to finish loading",
        "Espere a página terminar de carregar",
    ),
    (
        "Nothing to summarize on an error page",
        "Não há o que resumir em uma página de erro",
    ),
    // Built-in pages
    (
        "Search or enter an address to get started. Press ⌘L to jump to the address bar.",
        "Pesquise ou digite um endereço para começar. Use ⌘L para ir à barra de endereço.",
    ),
    (
        "Can't reach this page",
        "Não foi possível abrir esta página",
    ),
    ("Lume couldn't load", "O Lume não conseguiu carregar"),
    (
        "Check your connection and try again.",
        "Verifique sua conexão e tente de novo.",
    ),
    ("Try again", "Tentar de novo"),
    // External access question
    (
        "Allow external agents to control tabs?",
        "Permitir que agentes externos controlem abas?",
    ),
    (
        "An external agent (for example Claude Code in a terminal) will act with your own logins across the tabs it creates. Approvals do not exist yet: the agent can open pages and follow page instructions without asking you first. A tab becomes yours, and the agent loses it, when you click, type or navigate in it. Turning this off stops access immediately.",
        "Um agente externo (por exemplo, o Claude Code em um terminal) vai agir com os seus logins nas abas que ele criar. Ainda não existem aprovações: o agente pode abrir páginas e seguir instruções delas sem perguntar antes. Uma aba passa a ser sua, e o agente a perde, quando você clica, digita ou navega nela. Desligar esta opção interrompe o acesso na hora.",
    ),
    ("Allow", "Permitir"),
    ("Cancel", "Cancelar"),
    // Chat: start view and saved conversations
    ("Recent conversations", "Conversas recentes"),
    ("Today", "Hoje"),
    ("Yesterday", "Ontem"),
    ("New conversation", "Nova conversa"),
    ("What can I help with?", "O que você quer saber?"),
    ("Delete?", "Excluir?"),
    ("Delete {title}", "Excluir {title}"),
    ("Confirm: delete {title}", "Confirmar: excluir {title}"),
    (
        "Stop the current reply first",
        "Pare a resposta atual primeiro",
    ),
    // Chat: agent and model
    ("Agent", "Agente"),
    ("Model", "Modelo"),
    ("Model: {name}", "Modelo: {name}"),
    ("Search models", "Buscar modelos"),
    ("Models", "Modelos"),
    ("Loading models…", "Carregando modelos…"),
    ("No model found", "Nenhum modelo encontrado"),
    (
        "This agent does not offer a choice of model",
        "Este agente não oferece escolha de modelo",
    ),
    (
        "{agent} couldn't switch to {model}.",
        "{agent} não conseguiu mudar para {model}.",
    ),
    // Names and descriptions Claude Code gives its models.
    ("Default (recommended)", "Padrão (recomendado)"),
    (
        "For complex work and everyday tasks",
        "Para trabalhos complexos e tarefas do dia a dia",
    ),
    (
        "Most efficient for simpler tasks",
        "Mais eficiente para tarefas simples",
    ),
    (
        "For your toughest challenges",
        "Para os desafios mais difíceis",
    ),
    (
        "Fastest for quick answers",
        "O mais rápido para respostas curtas",
    ),
    (
        "Fast and affordable model for easier tasks.",
        "Modelo rápido e econômico para tarefas mais fáceis.",
    ),
    (
        "Legacy fast model for simpler tasks.",
        "Modelo rápido antigo para tarefas simples.",
    ),
    (
        "New conversation — wait for the current reply to finish",
        "Nova conversa: espere a resposta atual terminar",
    ),
    ("Close agent chat", "Fechar chat com o agente"),
    ("Close agent chat (Esc)", "Fechar chat com o agente (Esc)"),
    // Chat: messages
    ("Conversation", "Conversa"),
    ("Chat with {agent}", "Converse com {agent}"),
    (
        "Ask {agent} to look at or change the page you're viewing. Type @ to mention another open tab. It only starts when you send your first message or open the model list.",
        "Peça para {agent} ler ou mexer na página que você está vendo. Digite @ para citar outra aba aberta. Ele só inicia quando você envia a primeira mensagem ou abre a lista de modelos.",
    ),
    ("Jump to latest", "Ir para o fim"),
    ("Message {agent}…", "Mensagem para {agent}…"),
    ("Message the agent", "Mensagem para o agente"),
    ("Open tabs", "Abas abertas"),
    ("Send", "Enviar"),
    ("Send (Enter)", "Enviar (Enter)"),
    ("Try again (Enter)", "Tentar de novo (Enter)"),
    ("Stop reply", "Parar resposta"),
    ("Stopping…", "Parando…"),
    ("Thinking…", "Pensando…"),
    ("Copied", "Copiado"),
    ("Copy code", "Copiar código"),
    ("Copy message", "Copiar mensagem"),
    ("No page attached", "Nenhuma página anexada"),
    ("For: ", "Página: "),
    ("You stopped this reply.", "Você parou esta resposta."),
    ("New conversation started.", "Nova conversa iniciada."),
    ("Dismiss error", "Dispensar erro"),
    ("{agent} replied. {text}", "{agent} respondeu. {text}"),
    // Chat: agent start
    ("Finding {name}…", "Procurando {name}…"),
    ("Starting {agent}…", "Iniciando {agent}…"),
    (
        "Waiting for {agent} to be ready…",
        "Esperando {agent} ficar pronto…",
    ),
    (
        "{agent} could not reopen this conversation. It does not remember the messages above.",
        "{agent} não conseguiu reabrir esta conversa. Ele não se lembra das mensagens acima.",
    ),
    (
        "{agent} can't use {current} with your account. Using {next}.",
        "{agent} não pode usar {current} com a sua conta. Usando {next}.",
    ),
    // Chat: page actions
    (" — failed", " — falhou"),
    (" · {n} failed", " · {n} com falha"),
    ("Used {n} page actions", "{n} ações em páginas"),
    ("this tab", "esta aba"),
    ("Agent tab · {title}", "Aba do agente · {title}"),
    ("Untitled page", "Página sem título"),
    ("Looking at {tab}", "Lendo {tab}"),
    ("Looked at {tab}", "Leu {tab}"),
    ("Clicking in {tab}", "Clicando em {tab}"),
    ("Clicked in {tab}", "Clicou em {tab}"),
    ("Typing in {tab}", "Digitando em {tab}"),
    ("Typed in {tab}", "Digitou em {tab}"),
    ("Opening {host} in {tab}", "Abrindo {host} em {tab}"),
    ("Opened {host} in {tab}", "Abriu {host} em {tab}"),
    ("Going back in {tab}", "Voltando em {tab}"),
    ("Went back in {tab}", "Voltou em {tab}"),
    ("Going forward in {tab}", "Avançando em {tab}"),
    ("Went forward in {tab}", "Avançou em {tab}"),
    ("Scrolling in {tab}", "Rolando {tab}"),
    ("Scrolled in {tab}", "Rolou {tab}"),
    ("Waiting in {tab}", "Esperando em {tab}"),
    ("Waited in {tab}", "Esperou em {tab}"),
    ("Listing tabs", "Listando abas"),
    ("Listed tabs", "Listou as abas"),
    ("Opening a new tab", "Abrindo uma nova aba"),
    ("Opened a new tab", "Abriu uma nova aba"),
    ("Selecting a tab", "Selecionando uma aba"),
    ("Selected a tab", "Selecionou uma aba"),
    ("Closing a tab", "Fechando uma aba"),
    ("Closed a tab", "Fechou uma aba"),
    // Chat: permission question
    (
        "Let {agent} change this tab?",
        "Deixar {agent} mexer nesta aba?",
    ),
    (
        "{agent} wants to {verb} in “{title}”{host}. Allow changes to this tab for this conversation?",
        "{agent} quer {verb} em “{title}”{host}. Permitir mudanças nesta aba durante esta conversa?",
    ),
    ("click", "clicar"),
    ("type", "digitar"),
    ("open a page", "abrir uma página"),
    ("go back", "voltar"),
    ("go forward", "avançar"),
    ("Allow in this conversation", "Permitir nesta conversa"),
    ("wake", "acordar"),
    ("Don't allow", "Não permitir"),
    (
        "Answer the question above first",
        "Responda à pergunta acima primeiro",
    ),
    ("Allow this tab", "Permitir esta aba"),
    (
        "You allowed {agent} to change “{title}” in this conversation.",
        "Você permitiu que {agent} mexa em “{title}” nesta conversa.",
    ),
    (
        "That tab was closed, so nothing changed.",
        "Essa aba foi fechada, então nada mudou.",
    ),
    (
        "{agent} didn't change “{title}” because there was no answer in time.",
        "{agent} não mexeu em “{title}” porque não houve resposta a tempo.",
    ),
    (
        "You didn't allow {agent} to change “{title}”.",
        "Você não permitiu que {agent} mexa em “{title}”.",
    ),
    // Chat: errors
    (
        "{agent} refused this request. Try again later, or pick another agent above.",
        "{agent} recusou este pedido. Tente mais tarde ou escolha outro agente acima.",
    ),
    (
        "{agent} stopped unexpectedly.",
        "{agent} parou inesperadamente.",
    ),
    (
        "Your page work so far is unchanged. Restart {agent} to keep chatting — the conversation will start over.",
        "O que já foi feito nas páginas continua lá. Reinicie {agent} para continuar; a conversa vai recomeçar.",
    ),
    ("Restart {agent}", "Reiniciar {agent}"),
    (
        "Node.js is needed by {agent}.",
        "{agent} precisa do Node.js.",
    ),
    (
        "Lume couldn't find Node.js, which {agent} runs on. Install Node 22 or later, then try again. Check in Terminal: `node --version`",
        "O Lume não encontrou o Node.js, que {agent} usa para funcionar. Instale o Node 22 ou mais novo e tente de novo. Para conferir no Terminal: `node --version`",
    ),
    ("Lume couldn't find {name}.", "O Lume não encontrou {name}."),
    (
        "Install {agent}, then try again. Check in Terminal: `{name} --version`",
        "Instale {agent} e tente de novo. Para conferir no Terminal: `{name} --version`",
    ),
    (
        "Lume couldn't download the {agent} connector.",
        "O Lume não conseguiu baixar o conector de {agent}.",
    ),
    (
        "Check your connection, then try again.",
        "Verifique sua conexão e tente de novo.",
    ),
    (
        "Sign in with {agent}'s own command in Terminal, then try again. Lume never asks for your password or key.",
        "Entre na sua conta com o comando próprio de {agent} no Terminal e tente de novo. O Lume nunca pede sua senha ou chave.",
    ),
    (
        "Sign in with {agent}'s own command in Terminal ({cmd}), then try again. Lume never asks for your password or key.",
        "Entre na sua conta com o comando próprio de {agent} no Terminal ({cmd}) e tente de novo. O Lume nunca pede sua senha ou chave.",
    ),
    (
        "{agent} is not signed in.",
        "{agent} não está conectado à sua conta.",
    ),
    (
        "{agent} couldn't do that.",
        "{agent} não conseguiu fazer isso.",
    ),
    (
        "You can try again later, or pick another agent above.",
        "Você pode tentar mais tarde ou escolher outro agente acima.",
    ),
    ("Agent activity", "Atividade do agente"),
    ("Read only", "Somente leitura"),
    (
        "The agent can read pages but not change anything",
        "O agente pode ler páginas, mas não pode alterar nada",
    ),
    (
        "Allow until this task ends",
        "Permitir até o fim desta tarefa",
    ),
    ("Pause", "Pausar"),
    ("Take over", "Assumir"),
    ("Continue", "Continuar"),
    ("Close agent activity", "Fechar atividade do agente"),
    (
        "Close agent activity (Esc)",
        "Fechar atividade do agente (Esc)",
    ),
    ("Nothing here yet.", "Nada aqui ainda."),
    (
        "Let {agent} open a sleeping tab?",
        "Deixar {agent} abrir uma aba suspensa?",
    ),
    (
        "Let {agent} submit this form?",
        "Deixar {agent} enviar este formulário?",
    ),
    ("Let {agent} pay?", "Deixar {agent} pagar?"),
    ("Let {agent} delete?", "Deixar {agent} excluir?"),
    ("Let {agent} send this?", "Deixar {agent} enviar isto?"),
    (
        "Let {agent} download this file?",
        "Deixar {agent} baixar este arquivo?",
    ),
    (
        "{agent} wants to download “{file}” from “{title}” ({host}).",
        "{agent} quer baixar “{file}” de “{title}” ({host}).",
    ),
    (
        "{agent} wants to open a sleeping tab: “{title}”{host}.",
        "{agent} quer abrir uma aba suspensa: “{title}”{host}.",
    ),
    (
        "{agent} wants to submit a form in “{title}”{host}.",
        "{agent} quer enviar um formulário em “{title}”{host}.",
    ),
    (
        "{agent} wants to pay in “{title}”{host}.",
        "{agent} quer pagar em “{title}”{host}.",
    ),
    (
        "{agent} wants to delete something in “{title}”{host}.",
        "{agent} quer excluir algo em “{title}”{host}.",
    ),
    (
        "{agent} wants to send something in “{title}”{host}.",
        "{agent} quer enviar algo em “{title}”{host}.",
    ),
    ("Open the tab", "Abrir a aba"),
    ("Don't open", "Não abrir"),
    ("Allow once", "Permitir uma vez"),
    (
        "Paused. You are in control.",
        "Pausado. Você está no controle.",
    ),
    ("Working in {tab}", "Trabalhando em {tab}"),
    ("Agent is working", "O agente está trabalhando"),
    ("Click on {target}", "Clicar em {target}"),
    ("Click on an element", "Clicar em um elemento"),
    ("Type in {target}", "Digitar em {target}"),
    ("Type text", "Digitar texto"),
    ("Open a page", "Abrir uma página"),
    ("Go back", "Voltar"),
    ("Go forward", "Avançar"),
    ("Open a new tab", "Abrir uma nova aba"),
    ("Close a tab", "Fechar uma aba"),
    ("Choose a tab", "Escolher uma aba"),
    ("See the open tabs", "Ver as abas abertas"),
    ("Read the page", "Ler a página"),
    ("Scroll the page", "Rolar a página"),
    ("Wait for the page", "Esperar a página"),
    ("Other action", "Outra ação"),
    ("Not done", "Não foi feito"),
    ("You allowed it once", "Você permitiu uma vez"),
    (
        "You allowed it until this task ends",
        "Você permitiu até o fim desta tarefa",
    ),
    ("You allowed this tab", "Você permitiu nesta aba"),
    ("You said no", "Você disse não"),
    ("You did not answer in time", "Você não respondeu a tempo"),
    ("Cancelled", "Cancelado"),
    ("Refused", "Recusado"),
    ("No decision recorded", "Nenhuma decisão registrada"),
    ("It worked", "Funcionou"),
    ("It failed", "Falhou"),
    ("It did not finish", "Não terminou"),
    ("Ending not recorded", "Fim não registrado"),
    ("in “{tab}” ({host})", "em “{tab}” ({host})"),
    ("in “{tab}”", "em “{tab}”"),
    ("on {host}", "em {host}"),
    ("in a tab", "em uma aba"),
    // Lume page
    ("Lume page", "Página do Lume"),
    ("History", "Histórico"),
    ("Bookmarks", "Favoritos"),
    ("Downloads", "Downloads"),
    ("Downloading: {percent}%", "Baixando: {percent}%"),
    ("Cancel Download", "Cancelar Download"),
    ("Open Downloads Folder", "Abrir a Pasta de Downloads"),
    ("failed", "falhou"),
    ("cancelled", "cancelado"),
    ("file moved or deleted", "arquivo movido ou excluído"),
    ("Settings", "Configurações"),
    ("Search history", "Buscar no histórico"),
    ("Clear history…", "Limpar histórico…"),
    ("No history yet.", "Ainda não há histórico."),
    (
        "No history items match your search.",
        "Nenhum item do histórico corresponde à busca.",
    ),
    ("Remove", "Remover"),
    ("Remove from history", "Remover do histórico"),
    ("Clear list", "Limpar lista"),
    (
        "No downloads yet. Files you download will show here.",
        "Ainda não há downloads. Arquivos baixados aparecem aqui.",
    ),
    ("New folder", "Nova pasta"),
    ("Import from Comet", "Importar do Comet"),
    (
        "No bookmarks yet. Use the star in the address bar or import from Comet.",
        "Ainda não há favoritos. Use a estrela na barra de endereço ou importe do Comet.",
    ),
    ("General", "Geral"),
    ("Search engine", "Mecanismo de busca"),
    ("Theme", "Tema"),
    ("Match the system", "Igual ao sistema"),
    ("Light", "Claro"),
    ("Dark", "Escuro"),
    (
        "Reopen last tabs when Lume starts",
        "Reabrir as últimas abas quando o Lume iniciar",
    ),
    (
        "Put idle tabs to sleep after (minutes)",
        "Colocar abas inativas para dormir após (minutos)",
    ),
    ("0 means never.", "0 significa nunca."),
    ("Sites that never sleep", "Sites que nunca dormem"),
    (
        "Add a site that never sleeps",
        "Adicionar um site que nunca dorme",
    ),
    ("Add", "Adicionar"),
    ("No sites in this list.", "Nenhum site nesta lista."),
    (
        "The connection Agent chat uses.",
        "A conexão usada pelo chat com o agente.",
    ),
    (
        "No agent found. Install one to use Agent chat.",
        "Nenhum agente encontrado. Instale um para usar o chat com o agente.",
    ),
    ("Not installed", "Não instalado"),
    ("Privacy", "Privacidade"),
    ("Block ads", "Bloquear anúncios"),
    (
        "Sites where ads are allowed",
        "Sites onde anúncios são permitidos",
    ),
    (
        "Add a site where ads are allowed",
        "Adicionar um site onde anúncios são permitidos",
    ),
    (
        "Stop video and sound from starting by themselves",
        "Impedir que vídeo e som comecem sozinhos",
    ),
    ("Clear data", "Limpar dados"),
    (
        "Choose what to clear, then pick a period.",
        "Escolha o que limpar e depois o período.",
    ),
    ("Browsing history", "Histórico de navegação"),
    ("Cookies and site data", "Cookies e dados de sites"),
    ("Cache", "Cache"),
    ("Period", "Período"),
    ("Last hour", "Última hora"),
    ("Last day", "Último dia"),
    ("Last week", "Última semana"),
    ("Last month", "Último mês"),
    ("All time", "Todo o período"),
    ("Clear data…", "Limpar dados…"),
    (
        "Choose what to clear first.",
        "Escolha o que limpar primeiro.",
    ),
    (
        "Clear {what}? Period: {period}. This cannot be undone.",
        "Limpar {what}? Período: {period}. Não dá para desfazer.",
    ),
    ("Clear", "Limpar"),
    ("browsing history", "histórico de navegação"),
    ("cookies and site data", "cookies e dados de sites"),
    ("cache", "cache"),
    ("Cleared.", "Limpo."),
    (
        "Couldn't clear. Try again.",
        "Não foi possível limpar. Tente de novo.",
    ),
    ("Cookies", "Cookies"),
    (
        "Sites that may not use cookies",
        "Sites que não podem usar cookies",
    ),
    (
        "Add a site that may not use cookies",
        "Adicionar um site que não pode usar cookies",
    ),
    (
        "This list only blocks cookies. Other data a site keeps in the browser is not covered; use Sites with data below to delete it.",
        "Esta lista só bloqueia cookies. Outros dados que um site guarda no navegador não estão incluídos; use Sites com dados abaixo para excluí-los.",
    ),
    ("Sites with data", "Sites com dados"),
    ("Filter sites", "Filtrar sites"),
    ("No sites with data.", "Nenhum site com dados."),
    (
        "No sites match the filter.",
        "Nenhum site corresponde ao filtro.",
    ),
    ("Delete site data", "Excluir dados do site"),
    ("Downloads folder", "Pasta de downloads"),
    ("Default folder", "Pasta padrão"),
    ("Change downloads folder", "Mudar pasta de downloads"),
    ("Change folder…", "Mudar pasta…"),
    (
        "Ask where to save each file",
        "Perguntar onde salvar cada arquivo",
    ),
    ("No extensions available.", "Nenhuma extensão disponível."),
    ("Title", "Título"),
    ("Address", "Endereço"),
    ("Save", "Salvar"),
    ("Delete folder", "Excluir pasta"),
    (
        "Delete “{title}” and everything in it?",
        "Excluir “{title}” e tudo o que está nela?",
    ),
    ("Untitled folder", "Pasta sem título"),
    ("Untitled bookmark", "Favorito sem título"),
    ("Untitled file", "Arquivo sem título"),
    ("Open folder", "Abrir pasta"),
    ("Close folder", "Fechar pasta"),
    ("Move to…", "Mover para…"),
    ("Move to folder", "Mover para pasta"),
    ("Top level", "Nível principal"),
    ("Up", "Para cima"),
    ("Down", "Para baixo"),
    ("Delete", "Excluir"),
    ("Open", "Abrir"),
    ("Show in Finder", "Mostrar no Finder"),
    ("Show in File Explorer", "Mostrar no Explorador de Arquivos"),
    ("Pause Download", "Pausar Download"),
    ("Resume Download", "Retomar Download"),
    ("paused", "pausado"),
    ("Paused", "Pausado"),
    ("Menu", "Menu"),
    (
        "No bookmarks yet. Use the star in the address bar.",
        "Ainda não há favoritos. Use a estrela na barra de endereço.",
    ),
    (
        "Comet import is not available on Windows.",
        "A importação do Comet não está disponível no Windows.",
    ),
    ("Download progress", "Progresso do download"),
    ("Downloading", "Baixando"),
    ("Done", "Concluído"),
    ("Download failed.", "O download falhou."),
    (
        "The file was moved or deleted.",
        "O arquivo foi movido ou excluído.",
    ),
    ("{size} of {total}", "{size} de {total}"),
    ("{size} downloaded", "{size} baixados"),
    ("Importing from Comet…", "Importando do Comet…"),
    ("Added 1 bookmark.", "1 favorito adicionado."),
    ("Added {n} bookmarks.", "{n} favoritos adicionados."),
    (
        "No new bookmarks in Comet.",
        "Nenhum favorito novo no Comet.",
    ),
    (
        "Couldn't import from Comet: {error}",
        "Não foi possível importar do Comet: {error}",
    ),
    ("Remove site", "Remover site"),
    (
        "Changes the next new conversation.",
        "Vale para a próxima conversa nova.",
    ),
    (
        "Applies to pages opened after the change.",
        "Vale para páginas abertas depois da mudança.",
    ),
    (
        "Extensions use their own data. Clearing site data does not sign you out of them.",
        "As extensões usam dados próprios. Limpar dados de sites não desconecta você delas.",
    ),
    ("Bookmark This Page", "Favoritar Esta Página"),
    ("Show Bookmarks Bar", "Mostrar barra de favoritos"),
    ("Show bookmarks bar", "Mostrar barra de favoritos"),
    ("Manage Bookmarks", "Gerenciar favoritos"),
    ("Open in New Tab", "Abrir em nova aba"),
    ("More bookmarks", "Mais favoritos"),
    ("Bookmarks bar", "Barra de favoritos"),
    ("Empty folder", "Pasta vazia"),
    ("Bookmark this page", "Favoritar esta página"),
    ("Bookmark this page (⌘D)", "Favoritar esta página (⌘D)"),
    ("Remove bookmark", "Remover favorito"),
    ("Remove bookmark (⌘D)", "Remover favorito (⌘D)"),
    (
        "The Lume page is not shared with the agent",
        "A página do Lume não é compartilhada com o agente",
    ),
    ("Show All Downloads", "Mostrar Todos os Downloads"),
    (
        "Comet bookmarks file not found.",
        "Arquivo de favoritos do Comet não encontrado.",
    ),
    (
        "Comet bookmarks file is not valid.",
        "Arquivo de favoritos do Comet inválido.",
    ),
    // Pinned tabs and tab groups
    ("Pin Tab", "Fixar aba"),
    ("Unpin Tab", "Desafixar aba"),
    ("Return to {host}", "Voltar para {host}"),
    ("New Group", "Novo grupo"),
    ("Move to Group", "Mover para grupo"),
    ("Remove from Group", "Remover do grupo"),
    ("Rename", "Renomear"),
    ("Color", "Cor"),
    ("New Tab in Group", "Nova aba no grupo"),
    ("Ungroup", "Desagrupar"),
    ("Close Group", "Fechar grupo"),
    ("Group", "Grupo"),
    ("Pinned tabs", "Abas fixadas"),
    ("Blue", "Azul"),
    ("Green", "Verde"),
    ("Yellow", "Amarelo"),
    ("Orange", "Laranja"),
    ("Red", "Vermelho"),
    ("Pink", "Rosa"),
    ("Purple", "Roxo"),
    ("Gray", "Cinza"),
    // Appearance and model menu
    ("Change connection…", "Mudar conexão…"),
    ("Color theme", "Tema de cor"),
    ("Wallpaper", "Papel de parede"),
    ("Graphite", "Grafite"),
    ("Forest", "Floresta"),
    ("Sunset", "Pôr do sol"),
    ("Rose", "Rosa"),
    ("None", "Nenhum"),
    ("Dunes", "Dunas"),
    ("Mist", "Névoa"),
    ("Night", "Noite"),
    // API connections and errors
    ("Add connection", "Adicionar conexão"),
    ("Service", "Serviço"),
    ("Other", "Outro"),
    ("Name", "Nome"),
    ("API key", "Chave de API"),
    ("API key (optional)", "Chave de API (opcional)"),
    ("Paste API key", "Cole a chave de API"),
    ("Paste your API key.", "Cole a sua chave de API."),
    ("Optional", "Opcional"),
    ("Model (optional)", "Modelo (opcional)"),
    ("No key needed.", "Não precisa de chave."),
    ("Stored in macOS Keychain.", "Guardada nas Chaves do macOS."),
    (
        "Stored in Windows Credential Manager.",
        "Guardada no Gerenciador de Credenciais do Windows.",
    ),
    ("Key saved", "Chave salva"),
    ("No key", "Sem chave"),
    ("No key saved.", "Nenhuma chave salva."),
    (
        "Leave blank to keep saved key",
        "Deixe em branco para manter a chave salva",
    ),
    ("Remove saved key", "Remover chave salva"),
    ("Remove connection", "Remover conexão"),
    ("Edit {name}", "Editar {name}"),
    ("Remove {name}", "Remover {name}"),
    (
        "Remove “{name}”? Its saved key will be deleted.",
        "Remover “{name}”? A chave salva será excluída.",
    ),
    (
        "Key saved. A key belongs to one origin: changing scheme, host or port deletes it.",
        "Chave salva. A chave pertence a uma origem: mudar o protocolo, o endereço ou a porta a exclui.",
    ),
    (
        "Changing the address origin deletes the saved key. Paste the key again for the new address.",
        "Mudar a origem do endereço exclui a chave salva. Cole a chave de novo para o novo endereço.",
    ),
    ("Saved.", "Salvo."),
    (
        "Saved. The old key was deleted because the address origin changed.",
        "Salvo. A chave antiga foi excluída porque a origem do endereço mudou.",
    ),
    ("Removed connection", "Conexão removida"),
    ("Enter a name.", "Digite um nome."),
    (
        "Enter an https:// address (or http:// for localhost).",
        "Digite um endereço https:// (ou http:// para localhost).",
    ),
    (
        "Enter a valid model name.",
        "Digite um nome de modelo válido.",
    ),
    (
        "Key contains invalid characters.",
        "A chave tem caracteres inválidos.",
    ),
    (
        "You can add at most 20 connections.",
        "Você pode adicionar no máximo 20 conexões.",
    ),
    (
        "Connection no longer exists.",
        "Esta conexão não existe mais.",
    ),
    (
        "Check the connection details.",
        "Confira os dados da conexão.",
    ),
    (
        "Couldn't save the key in Keychain.",
        "Não foi possível salvar a chave nas Chaves do macOS.",
    ),
    (
        "Couldn't save the key in Windows Credential Manager.",
        "Não foi possível salvar a chave no Gerenciador de Credenciais do Windows.",
    ),
    (
        "Couldn't read the key from Keychain.",
        "Não foi possível ler a chave nas Chaves do macOS.",
    ),
    (
        "Couldn't read the key from Windows Credential Manager.",
        "Não foi possível ler a chave no Gerenciador de Credenciais do Windows.",
    ),
    (
        "Allow Keychain access for Lume, then try again.",
        "Permita que o Lume acesse as Chaves e tente de novo.",
    ),
    (
        "Check Windows Credential Manager for Lume, then try again.",
        "Confira o Gerenciador de Credenciais do Windows para o Lume e tente de novo.",
    ),
    ("{agent} couldn't start.", "{agent} não conseguiu iniciar."),
    (
        "Lume couldn't find its API agent helper.",
        "O Lume não encontrou o auxiliar do agente de API.",
    ),
    ("Saving…", "Salvando…"),
    (
        "The service did not accept the API key.",
        "O serviço não aceitou a chave de API.",
    ),
    (
        "The service is rate limiting requests. Try again later.",
        "O serviço está limitando os pedidos. Tente mais tarde.",
    ),
    (
        "The service does not have that model.",
        "O serviço não tem esse modelo.",
    ),
    (
        "The service redirected the request, which is not allowed.",
        "O serviço redirecionou o pedido, e isso não é permitido.",
    ),
    (
        "The service had a problem. Try again later.",
        "O serviço teve um problema. Tente mais tarde.",
    ),
    (
        "The service refused the request.",
        "O serviço recusou o pedido.",
    ),
    (
        "The service took too long to answer.",
        "O serviço demorou demais para responder.",
    ),
    (
        "The service could not be reached.",
        "Não foi possível falar com o serviço.",
    ),
    (
        "The connection to the service failed.",
        "A conexão com o serviço falhou.",
    ),
    (
        "The service returned an empty reply.",
        "O serviço enviou uma resposta vazia.",
    ),
    (
        "The service sent a reply Lume could not read.",
        "O serviço enviou uma resposta que o Lume não conseguiu ler.",
    ),
    (
        "The service model list was not valid.",
        "A lista de modelos do serviço não é válida.",
    ),
    (
        "The service model list was not valid JSON.",
        "A lista de modelos do serviço não é válida.",
    ),
    (
        "The service offered no models.",
        "O serviço não ofereceu nenhum modelo.",
    ),
    (
        "The service reported an error.",
        "O serviço informou um erro.",
    ),
    (
        "The browser tools could not be started.",
        "Não foi possível iniciar as ações do navegador.",
    ),
    ("The key was refused", "A chave foi recusada"),
    (
        "Check or replace the key in Settings.",
        "Confira ou troque a chave em Configurações.",
    ),
    ("Open Settings", "Abrir Configurações"),
    (
        "{agent} hit a rate limit.",
        "{agent} atingiu o limite de pedidos.",
    ),
    (
        "Couldn't reach {agent}.",
        "Não foi possível conectar a {agent}.",
    ),
    (
        "{agent} couldn't use that model.",
        "{agent} não conseguiu usar esse modelo.",
    ),
    (
        "Check the connection or try again.",
        "Confira a conexão ou tente de novo.",
    ),
    ("{host} says", "{host} diz"),
    ("This page says", "Esta página diz"),
    (
        "Leave site? Changes you made may not be saved.",
        "Sair do site? As alterações feitas podem não ser salvas.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> std::collections::BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|s| Some(s.split_once('}')?.0))
            .collect()
    }

    #[test]
    fn translations_keep_every_value_and_have_no_duplicate_key() {
        let mut seen = std::collections::HashSet::new();
        for (en, pt) in PT {
            assert!(seen.insert(en), "duplicate key: {en}");
            assert_eq!(names(en), names(pt), "{en}");
        }
    }

    #[test]
    fn fill_replaces_once_and_never_expands_a_value() {
        assert_eq!(
            fill(
                "{agent} em “{title}” {x}",
                &[("agent", "A"), ("title", "{agent}")]
            ),
            "A em “{agent}” {x}"
        );
        assert_eq!(fill("sem fim {agent", &[("agent", "A")]), "sem fim A");
    }
}
