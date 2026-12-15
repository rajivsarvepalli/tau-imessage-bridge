-- Send one message to a conversation, then report how it went.
--
-- argv: 1 = chat id (the guid, e.g. "iMessage;-;+15551234567"), 2 = path of a UTF-8 file with
-- the text, 3 = handle to fall back to ("+15551234567"), 4 = seconds before giving up.
--
-- Messages' dictionary is small: a chat has id, name and account. There is no "guid" property,
-- which is why the reference is `chat id …`, and no participant list is implied by a thread, so
-- the fallback addresses the person rather than the thread.
--
-- The text arrives in a file because AppleScript string literals cannot carry arbitrary quotes,
-- emoji or newlines safely, and the command line is not a place to put them.
on run argv
	set theId to item 1 of argv
	set theTextPath to item 2 of argv
	set theHandle to item 3 of argv
	set theLimit to (item 4 of argv) as integer

	set theText to read (POSIX file theTextPath) as «class utf8»

	tell application "Messages"
		with timeout of theLimit seconds
			if theId is not "" then
				try
					send theText to (chat id theId)
					return "chat:" & theId
				end try
			end if

			if theHandle is not "" then
				try
					set theParticipant to (first participant whose handle is theHandle)
					send theText to theParticipant
					return "participant:" & theHandle
				end try
			end if

			error "Messages has no chat " & theId & " and no participant with handle " & theHandle
		end timeout
	end tell
end run
