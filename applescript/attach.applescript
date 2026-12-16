-- Send one file as an attachment to a conversation, then report how it went.
--
-- argv: 1 = chat id (the guid, e.g. "iMessage;-;+15551234567"), 2 = the file's absolute path,
-- 3 = handle to fall back to ("+15551234567"), 4 = seconds before giving up.
--
-- `send`'s direct parameter takes either text or a file, so a file is sent by handing `send` a
-- POSIX file rather than by any "attach" verb — there is no such word in the dictionary. Unlike a
-- text there is no quoting problem to route around, so the path comes in as an argument and not
-- through a temp file; Messages reads the file itself, which is also why it must be a path the
-- *Messages process* can open. A file inside a 0700 directory the bridge created is readable by
-- this user, and Messages runs as this user.
--
-- The bridge has already checked the path is inside the thread's own workspace, is a regular file
-- and is under the size cap. This script does not re-check: it reports what Messages said.
on run argv
	set theId to item 1 of argv
	set thePath to item 2 of argv
	set theHandle to item 3 of argv
	set theLimit to (item 4 of argv) as integer

	set theFile to POSIX file thePath

	tell application "Messages"
		with timeout of theLimit seconds
			if theId is not "" then
				try
					send theFile to (chat id theId)
					return "chat:" & theId
				end try
			end if

			if theHandle is not "" then
				try
					set theParticipant to (first participant whose handle is theHandle)
					send theFile to theParticipant
					return "participant:" & theHandle
				end try
			end if

			error "Messages has no chat " & theId & " and no participant with handle " & theHandle
		end timeout
	end tell
end run
