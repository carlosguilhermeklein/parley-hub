![Parley Hub](docs/assets/images/readme/banner.webp)

<p align="center"><strong>Hub de conversa:</strong> WhatsApp, Microsoft Teams e Openfire/Spark num único app desktop nativo.</p>

Parley Hub é baseado no [ZapFast](https://github.com/crmne/zapfast), um cliente de WhatsApp nativo escrito em Rust com [egui](https://www.egui.rs). Ele mantém tudo o que o ZapFast faz e acrescenta recursos de atendimento e suporte a outras plataformas.

![Parley Hub com contas de WhatsApp, Microsoft Teams e Openfire/Spark lado a lado](docs/assets/images/readme/contas.webp)

## O que já funciona

Cada conta aparece na barra da esquerda com a cor da sua rede. Dá para ter vários números de WhatsApp, contas do Teams e contas do Spark ao mesmo tempo e trocar entre elas com um clique.

### WhatsApp

Tudo do ZapFast: mensagens, mídia, chamadas de voz e vídeo, histórico criptografado e vários números na mesma janela. Por cima disso, o Parley Hub acrescenta:

- **Assinatura de atendente por número:** cada número tem seu próprio liga/desliga e nome de atendente, que vai em negrito na primeira linha das mensagens enviadas (`*Nome:*`). Fica em Configurações → Atendente, ou no botão ao lado de Enviar.
- **Imprimir** fotos e documentos recebidos.
- **Enviar contatos** do WhatsApp para outra conversa.
- **Membros do grupo** com foto e número, e busca por nome ou número nos grupos grandes.
- **Assistente de respostas:** nas conversas escolhidas, o botão **Sugerir resposta** lê as mensagens mais recentes e escreve uma resposta com base numa base de conhecimento (um arquivo de texto), usando um servidor compatível com a API da OpenAI, como um proxy LiteLLM ou o Google AI Studio (a chave de API fica no cofre de senhas do sistema). A sugestão entra na caixa de texto: quem envia é sempre uma pessoa, e a mensagem vai assinada com o nome do assistente. Antes de qualquer envio para a IA, números (CPF, CNPJ, telefone, cartão), e-mails e senhas são removidos. Fica em Configurações → Assistente de respostas, e cada conversa é ligada pelo menu **⋯** dela.

| Conversa | Detalhes do grupo |
|---|---|
| ![Conversa no WhatsApp](docs/assets/images/readme/whatsapp.webp) | ![Membros do grupo com busca](docs/assets/images/readme/grupo.webp) |

### Microsoft Teams

- Conversas individuais e em grupo, com histórico e mensagens ao vivo.
- Equipes e canais, e o feed de atividade.
- Responder, reagir, editar e apagar mensagens.
- Enviar e receber arquivos.
- Buscar pessoas no diretório, inclusive de outras organizações.
- Chamadas de voz e vídeo, individuais ou em grupo: ligar, atender, silenciar, ligar a câmera e desligar (Windows; experimental).
- Entrar numa reunião agendada pelo chat dela, com voz ou vídeo, depois que alguém já a iniciou no Teams (Windows; experimental).

| Conversa | Equipes e canais |
|---|---|
| ![Conversa no Microsoft Teams](docs/assets/images/readme/teams.webp) | ![Equipes e canais do Teams](docs/assets/images/readme/teams-canais.webp) |

### Openfire/Spark (XMPP)

- Login como o Spark: usuário simples, usuário do Windows e certificado fixado.
- Lista de contatos com presença, conversas e salas.
- Arquivos, confirmação de entrega e aviso de digitando.
- Responder, encaminhar e chamar a atenção de um contato.
- Mensagem em massa para vários contatos, como no Spark.

![Sala do Openfire/Spark](docs/assets/images/readme/spark.webp)

### Entre as redes

- **Encaminhar** uma mensagem de uma rede para outra, por exemplo do WhatsApp para o Teams.

Nenhuma conta é obrigatória: use só as plataformas que precisar.

## Ainda não tem

- Chamadas pelo Spark. No Teams, iniciar uma reunião (só dá para entrar numa que já começou) e compartilhar a tela.

Os prints usam o modo demo, com conversas fictícias: `cargo run --features demo -- --demo-page hub`. As telas acima são as páginas `hub`, `chat`, `group-admin`, `teams`, `teams-channels` e `spark`, capturadas com `--demo-shot arquivo.png --demo-size 1280x800`.

## Compilar no Windows

Requisitos: Rust (versão em `rust-toolchain.toml`), Visual Studio Build Tools com C++, CMake (vem com o Build Tools) e [Strawberry Perl](https://strawberryperl.com) à frente do Perl do Git no `PATH`.

```powershell
cargo test --locked
cargo build --locked --release
```

O executável sai em `target\release\parley-hub.exe`. O workflow `Build Windows` gera o instalador `.msi` e o `.zip` portátil.

Parley Hub e ZapFast podem ficar instalados lado a lado: cada um tem sua pasta de dados, seu instalador e suas notificações.

## Créditos e licença

Licença MIT. Baseado no ZapFast, © 2026 Carmine Paolino (ver [LICENSE](LICENSE) e [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)).

Projeto independente, sem vínculo com WhatsApp, Meta, Microsoft ou Ignite Realtime.
