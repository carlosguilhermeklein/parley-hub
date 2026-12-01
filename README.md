# Parley Hub

**Hub de conversa:** WhatsApp, Microsoft Teams e Openfire/Spark num único app desktop nativo.

Parley Hub é baseado no [ZapFast](https://github.com/crmne/zapfast), um cliente de WhatsApp nativo escrito em Rust com [egui](https://www.egui.rs). Ele mantém tudo o que o ZapFast faz e acrescenta recursos de atendimento e suporte a outras plataformas.

## O que já funciona

- Tudo do ZapFast: mensagens, mídia, chamadas, histórico criptografado, várias contas de WhatsApp na mesma janela.
- **Assinatura de atendente por número:** cada número conectado tem seu próprio liga/desliga e nome de atendente, que vai em negrito na primeira linha das mensagens enviadas (`*Nome:*`). Fica em Configurações → Atendente, ou no botão ao lado de Enviar.

## Em construção

| Fase | Entrega |
|---|---|
| 1 | Contas Openfire/Spark (XMPP): conversas, salas, presença e arquivos |
| 2 | Contas Microsoft Teams: conversas, canais e arquivos |
| 3 | Chamadas pelo Teams |

Nenhuma conta é obrigatória: use só as plataformas que precisar.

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
