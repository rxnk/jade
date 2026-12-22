# Joins a voice channel and plays a song through jade, to check that it works for real.
#
#   pip install discord.py "wavelink @ git+https://github.com/atefcodes/Wavelink"
#   DISCORD_TOKEN=... GUILD_ID=... CHANNEL_ID=... JADE_PASSWORD=... python scripts/live.py

import asyncio
import os

import discord
import wavelink

bot = discord.Client(intents=discord.Intents.default())


@bot.event
async def on_ready():
    node = wavelink.Node(
        uri=os.getenv("JADE_URI", "http://127.0.0.1:2333"),
        password=os.environ["JADE_PASSWORD"],
    )
    await wavelink.Pool.connect(nodes=[node], client=bot)

    guild = bot.get_guild(int(os.environ["GUILD_ID"]))
    channel = guild.get_channel(int(os.environ["CHANNEL_ID"]))
    player = await channel.connect(cls=wavelink.Player)

    tracks = await wavelink.Playable.search("never gonna give you up")
    await player.play(tracks[0])

    for _ in range(30):
        await asyncio.sleep(1)
        print(f"{player.position / 1000:.1f}s  ping {player.ping}ms")

    await player.disconnect()
    await bot.close()


@bot.event
async def on_wavelink_track_start(payload):
    print("playing", payload.track.title)


@bot.event
async def on_wavelink_track_exception(payload):
    print("failed:", payload.exception)


bot.run(os.environ["DISCORD_TOKEN"])
