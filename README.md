# hackathon-notification-bot
Discord bot that notifies about new hackathons.

Currently, the bot echoes every nonempty text message from human users in channels
it can access, including direct messages. It ignores bot messages and disables
mentions in its responses to avoid repeated pings. Attachments are not echoed.

## Run the echo bot

1. Create an application and bot in the [Discord Developer Portal](https://discord.com/developers/applications).
2. On the **Bot** page, enable **Message Content Intent** under **Privileged Gateway Intents**.
3. Invite the bot to your server using the `bot` OAuth2 scope with **View Channels**
   and **Send Messages** permissions. For threads, also grant **Send Messages in Threads**.
4. Set the token and run:

   ```bash
   export DISCORD_TOKEN='your-bot-token'
   cargo run
   ```

Send a text message in a channel the bot can access to receive the same text back.
Press Ctrl+C to shut down. Keep the token secret; the app reads it from the
environment and does not automatically load `.env` files.
