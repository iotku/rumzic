## Command List
Currently, the bot defaults to "!" for the command prefix, therefore to use **play** you would type **!play** into the messagebox.

Note: PMing the bot doesn't need the prefix for commands, so **!summon** would just be **summon**

### Control
| Command  | Info                                      | Notes                                         |
|----------|-------------------------------------------|-----------------------------------------------|
| summon   | Bot joins sender's channel                | PM the bot if you are not in the same channel |
| help     | Link to this page                         |                                               |
| saveconf | Save volume and channel                   | Also happens when the bot shuts down          |
| reload   | Reload `whitelist.txt` and the local files | See [Allowed URLs](README.md#allowed-urls) and [Local music](README.md#local-music) |
| uinfo    | Certificate hash of the bot               |                                               |

### Playback
| Command                              | Info                                     | Notes                                                             |
|--------------------------------------|------------------------------------------|-------------------------------------------------------------------|
| play/add [ID, URL or search]         | Play track via ID, URL or YouTube search | Numeric IDs of local files are found with **search**              |
| playnow [ID, URL or search]          | Play it immediately                      |                                                                   |
| playnext/addnext [ID, URL or search] | Add it after the current track           |                                                                   |
| random/rand [#]                      | Add random tracks                        | From local files, 5 at most by default                            |
| radio                                | Starts/Stops "Radio Mode"                | Shuffles through local files whenever the playlist runs out       |
| stop                                 | Stop playing track                       | Ends "Radio Mode". **play** without arguments restarts the track  |
| skip/next [#]                        | Skip # amount of tracks                  | Default 1. Only skips 1 if there are less than # tracks left      |

### Playlist
| Command                                | Info                                     | Notes                                      |
|----------------------------------------|------------------------------------------|--------------------------------------------|
| list                                   | Show current track list                  |                                            |
| search/find [Artist Name / Track Name] | Find tracks from local files             | Shows the ID to use with **play**          |
| more                                   | Show additional results from list/search |                                            |
| less                                   | Show previous results from list/search   |                                            |

### Audio
| Command            | Info                             | Notes                                                                   |
|--------------------|----------------------------------|-------------------------------------------------------------------------|
| volume/vol [1-100] | Set volume percentage            |                                                                         |
| target             | Send audio to you directly       | Works no matter what channel you are in as long as Whispers are enabled |
| untarget           | Don't send audio to you directly | Removes you from the list of targets                                    |
| retarget           | Send the list of targets again   | Only needed if targets stopped receiving audio                          |

## Web interface

Playlists, albums and internet radio are only available in the [web interface](README.md#web-interface). Commands work as usual while
a station is playing: `skip`, `play` or `stop` leave it.

## Playing local files
`rumzic scan [path/to/music/directory]` creates the list of files, see [Local music](README.md#local-music).
