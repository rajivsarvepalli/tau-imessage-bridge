-- Does Messages know this conversation, and what is it called?
--
-- argv: 1 = chat id (the guid). Prints "id name=…". Raises -1728 when there is no such chat.
-- Raising is the point: the daemon reads that as "the thread is not openable, skip the
-- reaction" rather than silently right-clicking whatever window happens to be in front.
on run argv
	set theId to item 1 of argv
	tell application "Messages"
		with timeout of 20 seconds
			set theChat to (chat id theId)
			return (id of theChat) & " name=" & (name of theChat)
		end timeout
	end tell
end run
